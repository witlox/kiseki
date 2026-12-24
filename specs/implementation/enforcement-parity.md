# Implementation plan: enforcement parity (proven = specified = enforced)

> **PRIORITY CHANGED, 2026-12-13 — read before picking up this programme.**
> The user redirected: **perf gates first, and never losing data.** Those are
> the system's premise; enforcement parity is secondary to them. This document
> stays the record of what was decided and measured, and Phase 18 plus the 22c
> row audit remain live work — but new effort goes to the two gate classes
> below until that changes.
>
> | Premise | Gate today | State |
> |---|---|---|
> | Performance | `make perf-gate` (`Makefile:201`) | **Not in CI** — zero matches in `.github/workflows/`. Relative gate (current tree vs pinned sha), so a stale pin makes it pass *trivially*: the pin `e00c9e5` predates `88d9d53` (#226) and `ea0b070` (#269), so giving those gains back still clears `min_ratio`. |
> | Performance | per-layer probes | `crates/kiseki-raft/tests/fsync_isolation.rs` landed 2026-12-13 (`8b43f2f`) — first isolation numbers. In Tier 1. |
> | Performance | `hot-path-trace` spans | Compiled by **no** CI lane; default-off feature, so a stock binary emits nothing. |
> | Never lose data | shard restart survival | The 2026-12-13 sequence-collision fix (`0c759a6`) was a live data-loss defect no gate would have caught. Its tests are in-module in `persistent_store.rs`. |
> | Never lose data | Tier 3 e2e | 79 tests, **not run since 2026-05-05**, when the suite held 31. Unmeasured. |
>
> Order of work: measure the gate (run it), ratchet the pin with the measured
> ratio in the commit, then make it gate. Do not bump a pin without running it
> — that is the defect this programme exists to remove.

**Status**: Planned.
**Date opened**: 2026-12-12.
**Predecessor**: `specs/implementation/post-2026-05-03-sweep.md` (Phase 17 follow-ups).
**Driver**: `specs/escalations/2026-12-11-proven-rules-not-enforced.md` — 24/24 Anneal
receipts untainted, `0 sorry`, and 30 of 145 verified kernel `pub fn` have no production
caller. The proof suite is green *because* the shipped path does not consult the rule.

**Cross-references**: `specs/architecture/build-phases.md` (phase spine; this plan
continues at Phase 18), `specs/architecture/enforcement-map.md` §"Verified enforcement
status (2026-12-11)", `verification/kernel-coverage-allow.txt` (the orphan set),
`specs/architecture/adr/050-*.md`..`053-*.md` (four `Proposed`, zero implementation),
`docs/architecture/formal-verification.md`.

---

## Context

The 2026-12-11 boundary audit (`specs/escalations/2026-12-11-proven-rules-not-enforced.md`)
established that Kiseki's proof suite is sound and its enforcement is not. All 24
Anneal Receipt v3 files are untainted, `0 sorry`, single-axiom, and every
`sources[].sha256` matches the on-disk kernel byte-for-byte. The defects are all on
the other side of the boundary: **a proven rule is not an enforced rule.** Where a
kernel predicate has no live caller, the proof passes regardless of what the shipped
path does, so nothing detects the divergence.

Three states must be kept distinct, and today they are conflated:

| State | Meaning | Current count |
|---|---|---|
| **Specified** | written in `specs/invariants.md` | 211 invariants / 22 families |
| **Proven** | a function satisfies a Lean contract | 153 fns across 24 units |
| **Enforced** | the shipped path applies it | **11 of 128** enforcement-map rows verified |

The gap, measured: **30 of 145 verified kernel `pub fn` have no production caller**
(32 allowlisted, 2 of which are detection false positives). **4 ADRs are `Proposed`
with zero lines of implementation.** **117 of 128** enforcement-map rows have never
been checked against code; of the 40 that were deep-read, **19 were not enforced
(47.5%)**.

The outcome this plan targets is parity: every proven rule has a live production
caller and a falsifiable test; every specified invariant is either enforced or
explicitly marked unbuilt; and the gates can no longer go green without having run.

### Two nearly-disjoint lists — the framing that matters

"Wire the 32 orphans" does **not** close the blockers. Three of the four shipping
blockers are *depth-2* cases — the kernel is called, by a function nothing invokes —
and are absent from `verification/kernel-coverage-allow.txt`:

- **B1** `can_remove_device_state` via `kiseki-chunk/src/evacuation.rs:41→:49` (zero callers)
- **B2** `can_gc_chunk_with_hold` via `kiseki-control/src/retention.rs:78` (zero callers)
- **N5** `is_same_tenant_u128` via `kiseki-control/src/iam.rs:137` (zero callers)

Driving the allowlist to zero would leave three of four blockers open. **The plan
tracks both lists.** This is also why Phase 22b (making the depth-2 check gating) is
load-bearing rather than cosmetic.

## Decisions taken

| # | Decision | Consequence |
|---|---|---|
| 1 | **Wire everything; build what's missing.** No rule is deleted because its policy is unimplemented. | ADRs 054/055/056 become necessary — see Phase 21. |
| 2 | **Code only; flag spec issues.** No existing frozen `Spec.lean` predicate is edited. | S2/I-NG22 is worked around by *appending* a new predicate, not weakening the old one. Escalation filed instead. |
| 3 | **Known items first; the 117-row audit is its own phase.** | Remediation stays sequenced behind evidenced findings. *Measurement* starts in parallel at Phase 18 — see Phase 22c. |
| 4 | **Lifecycle state lives in control-plane Raft.** | Closes I-N1/I-N5 as a side effect. Largest single item. ADR-027 forbids `kiseki-control → kiseki-log`, so this needs a port/adapter. |
| 5 | **Drain does both voter replacement and fragment migration.** | Makes ADR-054 in-scope, which is what makes `migration_within_concurrency_cap` honestly wirable. |
| 6 | **Fail closed on both retention and audit-GC.** | `SetRetentionHold` rejects until enforcement lands; an unregistered audit consumer blocks delta-GC with the I-A5 valve alerting. |
| 7 | **Reverse index `chunk_id → {namespace}`** for retention attribution. | Hot write path untouched; a second structure to keep consistent. |

### Corrections to the prior framing

Six things I had wrong, two of which change the plan's shape:

1. **Two "orphans" are already enforced.** `spiffe_san_kernel::is_ascii_byte` and
   `is_ascii_lowercase_byte` are called at `crates/kiseki-gateway/src/native/canonical_san.rs:131,139`
   on the live mTLS accept path (`san_interceptor.rs:204`, `tcp_framed/listener.rs:248`).
   `kernel-coverage.py:93-95` requires `\bname\s*\(`, so a bare fn reference passed to
   `.all()` matches nothing. **Fix is ~15 lines of Python, not Rust**, and it goes first.
2. **`verification/kernel-coverage.py` is the plan's own instrumentation.** Four
   false-positive classes make the depth-2 count (~53) overstate reality by ~20. Every
   number this plan reports about itself depends on this file being right.
3. **A kernel rustdoc fix forces a receipt regeneration.** `verify.sh:120-141` sha256s
   every `sources[]` entry, so N16's `# Safety` correction at
   `crates/kiseki-client/src/ffi_kernel.rs:98-102` and the false overflow-checks claim at
   `crates/kiseki-block/src/extent_kernel.rs:30` each cost a regen. **Batch all kernel
   doc edits into Phase 19c**, and impose the standing rule below.
4. **Half the BDD honesty fix ships immediately.** Both affected scenarios are
   `@library`, not `@integration` (`multi-node-raft.feature:193`, `operational.feature:114`),
   and `execute_drain` already works against `CapturingAdapter`. Only the *new*
   `@integration` scenario waits for ADR-035's 2026-12-13 amendment.
5. **The N14 policies are less absent than the escalation implies.**
   `CxiAttestationEnvelope` exists (`kiseki-proto/src/native_contract.rs:217`) with the
   size caps already documented at `:214-215`; `TrustedCompute` exists as a namespace
   class (`handle_token.rs:43`). Only the verifier and the `crypto_shred_policy` field
   are missing.
6. **The B5 BDD fabrication is dead code.** `advisory.rs:558-564` is bound to no
   scenario — the I-WA16 scenario doesn't exist and must be written, not fixed. Same
   defect at `:567-575` (fabricates the I-WA17 rate limit), not in the escalation.

### The open-ADR set is 11, not 4 — and most of it is a truth pass

Added 2026-12-12 after auditing every ADR status line rather than only 050–053.
**Seven more ADRs carry a non-`Accepted` status, and four of those are substantially
built.** Implementation outran the status lines by roughly six months; the commits are
in the log (`8ef8b4e` ADR-047 phases 1–5b, `e1d9508` ADR-048, `53f9c59`/`c1c2587`
ADR-049 phases 1–5b, all May–June 2026) while every status line still reads `Proposed`.

| ADR | Status line | Reality | Remaining work |
|---|---|---|---|
| **025** storage-admin-api | Proposed | **BUILT** — 26 RPCs, all with real handlers (`kiseki-server/src/storage_admin.rs`, 3899 lines), served at `runtime.rs:3240`; the `unimpl()` stub has zero call sites | 5 addendum RPCs absent from proto entirely; I-D5 precondition; de-mock the BDD |
| **043** system-library-ffi | Proposed (rev 4) | **BUILT** — `kiseki-fuse-sys` + `kiseki-fuse` exist (~4341 lines), `fuser` is fully gone from `Cargo.lock`, plan doc marked Complete 2026-05-09 | Open item B only: *an external FIPS-evaluator letter*. Zero code. Treat as done for ordering. |
| **047** decoupled-write-ack | Proposed (rev 2, "ready for build-phase planning") | **BUILT** — intent store, committer, watermark, per-surface split across 34 files; 7 dedicated integration tests; synchronous fallback deliberately ripped (`9290e3b`) | **All 3 promised metrics missing**; gate-2 adversary review; I-L2/I-CS1 truth pass |
| **048** slab-ec-compactor | Proposed | **BUILT** — 9 of 11 sub-phases, ~31k lines across 20 files, runtime-wired | No LRU slab cache (5.6); 3 of 4 metrics; **4 BDD scenarios never written**; and it shipped without the adversary review its own header declares mandatory |
| **045** tiered-namespaces | Proposed | **PARTIAL** — §D1–D5 built and wired through to `alloc_in_tier` | §D6 quota accounting (self-deferred on IAM), §D7, zero BDD |
| **049** cluster-device-inventory | Proposed | **PARTIAL — 5 of 8 phases** | Phase 4 admin surface, phase 6 migration command, phase 8 gate-2 |
| **049** bdd-impact-survey | *no status line* | **Not an ADR** — a survey with no `## Decision`, misfiled into `adr/` | Relocate out of `adr/`. Note this frees no number: 049 is legitimately taken, and this plan already reserves 054–056, so the first unclaimed number is **057**. |

**ADR-046 is REJECTED-with-record** (built, measured flat, reverted) — correctly retained
as a decision record, no work. **ADR-040's status line contains a literal unexpanded
`${THIS_COMMIT}`.**

**Correction to a correction: ADR-050 is NOT blocked on ADR-049.** `DeviceEntry` is live
production code at `crates/kiseki-common/src/metadata.rs:72`, already carried in the
control-plane Raft catalog (`metadata.rs:475` `inventories: BTreeMap<NodeId,
NodeDeviceInventory>`) and already snapshot-serialized. ADR-050 needs two
`#[serde(default)]` fields on it, a counter, and a `can_remove()` call at
`storage_admin.rs:588` — not a prerequisite subsystem. Decision 4's device half is
therefore already satisfied; only drain state is still an in-process mutex.

**But ADR-050 has a real design blocker that is not about sequencing.** ADR-049 rev 5
§D8.2 made fast-tier mounts always LVM-backed, and ruled that aggregation is an OS
concern invisible to kiseki: *"An LVM-backed mount appears as one `DeviceEntry` — the
resolver does not see (or care about) the underlying PVs"* (`049-...md:1303-1312`), with
`media_class` read from the slowest PV. So a `DeviceEntry` may span N physical disks, and
**I-D5's "device" (a disk you can unplug) is not ADR-049's `DeviceEntry` (a mount)**.
ADR-050's open question 1 (`chunk_count` vs `fragment_count`) and open question 2 (where
lifecycle state lives) are the same granularity mismatch surfacing on two axes. Resolve
the granularity in ADR-050 rev 2 before any code.

### Three more gates that pass without running

The audit found three instances of this plan's own core failure mode that it had not
catalogued. All three are Phase 18 work:

1. **`specs/features/device-inventory.feature` had 8 scenarios (DI-1..DI-7 plus DI-4b) and
   zero step implementations, and the suite reported them green.** They carried no
   `@deferred-feature`, `@e2e-deferred` or `@slow` tag, so `acceptance.rs:756` admitted
   them; cucumber reports undefined steps as *skipped*; `filter_run_and_exit` exits
   non-zero only on `execution_has_failed()`; and **`fail_on_skipped` was never called
   anywhere in the crate**. Eight scenarios of inert paper counted as coverage.

   Reproduced 2026-12-12 — `KISEKI_FEATURE_FILTER=device-inventory cargo test -p
   kiseki-acceptance --test acceptance` printed `8 scenarios (8 skipped)`, `8 steps
   (8 skipped)`, every Background line reading "Background step failed", and
   **exited 0**.

   **CLOSED 2026-12-12** (commit on `parity/enforcement-phase-18`): all 8 tagged
   `@deferred-feature` pointing at ADR-049 phase 6, and `.fail_on_skipped()` added to
   the runner so a skipped step is a failure from now on. A full-suite run confirmed
   those 8 were the **only** undefined steps in all 28 features, so the new gate starts
   green rather than needing a grace period. Remove the tags in the commit that lands
   the steps.
2. **`specs/features/storage-admin.feature:134-138` — "RemoveDevice blocked if device has
   data" — passes while production does the opposite.** The step at
   `crates/kiseki-acceptance/tests/steps/admin.rs:1216-1237` implements the check inside
   the test (`if d.used_bytes > 0 && d.status != Decommissioned`) against an 863-line
   in-memory model in `kiseki-control/src/storage_admin.rs`, never calling the server.
   The real handler at `storage_admin.rs:588-614` checks only `id.is_empty()`. **This
   green scenario is why B1 survived to December.** It is the same defect class as the two
   self-driving drain steps already in Phase 18f, so it joins that tranche.
3. **ADR-048 shipped without the adversary review its own header declares required before
   implementation**, and no `specs/findings/*adr048*` exists. Its five named gate-1 risks
   are formally unreviewed, including two with open questions about a cache that was never
   built.

### The third leg: invariants cited by code but absent from the catalogue

This plan tracked Proven ↔ Enforced. The audit found a gap in the **Specified** leg that
is arguably worse, because it inverts the usual direction — *code cites invariant IDs the
authoritative catalogue does not define*:

| IDs | Owner | In `specs/invariants.md` | Hits in `crates/` |
|---|---|---|---|
| `I-TQ1..I-TQ4` | ADR-045 | ~~**0**~~ → promoted | 0 |
| `I-SE1..I-SE6` | ADR-048 | ~~**0**~~ → promoted | 4 |
| `I-DI1..I-DI13` | ADR-049 | ~~**0**~~ → promoted | 18 (`I-DI8` alone) |
| `I-CP-Move` | ADR-049 | ~~**0**~~ → promoted | 22 |

ADR-043's `I-FUSE-1..8` *were* promoted (`specs/invariants.md:358`), so the pattern
exists and these three simply skipped it.

**RESOLVED 2026-12-14 (this was Phase 22a's item).** All of the above are now in
`specs/invariants.md`, each with a provenance clause naming the owning ADR and its
Status, and each marked `Proposed` with enforcement UNVERIFIED — a promotion records
the rule, it does not evidence a caller.

Three corrections to this table as it was written:

1. **The `I-DI` family is thirteen, not ten.** ADR-049 §D4.6 also defines `I-DI11`
   (per-WAL age bound), `I-DI12` (batched barrier, with its load-bearing
   separate-`Database` precondition) and `I-DI13` (derivation is observable). The row
   above said `I-DI1..I-DI10`, so the undercount was in this plan, not only in the
   catalogue.
2. **Two more orphans existed that this table missed** — `I-SF8` (ADR-030, **Accepted**)
   and `I-CP9` (ADR-040, **Accepted**). Both are worse than the four rows above,
   because both ADRs are Accepted and both state in writing that the invariant was
   added to `specs/invariants.md`. Promoted the same day. Total promoted: **26**.
3. **The recount is done, and it breaks a published claim.** The catalogue is now
   **211 invariants across 22 families** (was 185/19). Because the three new families
   carry no proof, "covers all 19 invariant families" is no longer true as written —
   the honest figure is **19 of 22**. Corrected in root `CLAUDE.md`,
   `specs/architecture/enforcement-map.md`, `specs/fidelity/INDEX.md` and
   `docs/README.md`. The `verification/README.md` misattributions referenced below are
   **not** addressed by this pass.

### Observability is the consistent casualty

Across three ADRs the functional path shipped and the metric did not: 3 of 4 ADR-048
metrics, **3 of 3** ADR-047 metrics (`intent_pending_total`, `apply_lag_seconds`,
`stability_watermark_seq` — zero hits each), and ADR-045's
`kiseki_namespace_tier_spill_total`. For ADR-047 this is load-bearing rather than
cosmetic: watermark-stall (its Risk 1) and unbounded intent accumulation (Risk 6) are the
two named liveness risks, and **neither is observable in production**. Add a Phase 18i for
the seven missing metrics — cheap, and it is what makes the rest of this programme
measurable.

### Progress (branch `parity/enforcement-phase-18`)

| Item | State | Effect |
|---|---|---|
| **18a** detection fix (`kernel-coverage.py`) | **landed** | orphans 32 → 30; depth-2 53 → **8 real + 28 test-only** |
| I-SF7 inline threshold wired to the kernel | **landed** | orphans 30 → **29**; the byte-identical hand copy at `shard_inline_threshold.rs:126` is gone |
| **18b** enforcement-map Proven/Enforced split | **landed** | 117 rows; **73** name a proven fn, **12** have a checked enforcement verdict |
| BDD honesty gate (`fail_on_skipped` + 8 `@deferred-feature`) | **landed** | `device-inventory.feature` can no longer report 8 stepless scenarios as green |
| `invariant-attribution` gate (22a, pulled early) | **landed** | **54** over-claims baselined shrink-only; wired into `make check` + CI |
| ADR hygiene (duplicate 049, ADR-040 `${THIS_COMMIT}`) | **landed** | `adr/` and the docs mirror agree at **52** (053 after this row was written; ADR-052 and ADR-053 were later deleted as duplicates — see the 2026-12-13 frugality review) |
| **18d** audit visibility + authorization | **landed 2026-12-12** | see "Phase 18d" below; N5 closed by renaming, the real defect was authorization |
| **18e** shard topology and log | **landed 2026-12-12** | `is_cross_shard_exdev` wired; **2 items blocked**, same root cause; a High-severity midpoint defect found en route |
| **18f** BDD honesty part (a) | **landed** | see "Phase 18f outcome"; three fabricated depth witnesses removed |
| **ADR-057** audit emission + alerting seam | **Accepted rev 2; §4 + claim 2 landed 2026-12-13** | emitted events with real callers 5 → 7. Claim 2 also unparked as 2 `@integration` scenarios. **Not a Phase 18–22 item** — it came out of the 2026-12-13 escalations and has no home in the phase structure below |
| **22c** the 117-row audit | **inspection done + first tranche landed 2026-12-13** | baseline corrected below: the backlog was **106, not 117**; 6 known-but-untranscribed findings verified and recorded, so **100 remain**. I-A6 and I-L6 grew new sub-findings on re-verification |

Two numbers worth carrying forward, both worse than the plan first assumed:

- **The honest enforcement figure is 79 of 145**, not the 115/145 the old gate
  printed. 145 = 79 genuinely reachable + 29 orphans + 8 dead-wrapper + 28
  reachable only from test code. The 28 are newly visible and include
  `extent.rs::checked_end` — cited elsewhere as the canonical wiring example —
  whose only callers are in its own `#[cfg(test)]` module, and
  `lease_store.rs::check_fencing_token`, whose doc comment claims it sits on the
  write path "BEFORE dedup short-circuit (gate-1 F-H4)" while only its own tests
  call it.
- **`verification/README.md` carries 54 unsupported invariant claims**, not the
  audit's "at least 24". So root `CLAUDE.md`'s "covering all 19 invariant
  families" is unsafe to quote until Phase 22a clears the baseline.

### Standing rules

- **No byte of any `crates/*/src/*_kernel.rs` changes outside Phase 19** — including
  comments. Add `git diff --quiet -- 'crates/*/src/*_kernel.rs'` as a pre-commit check.
  A stray rustdoc fix costs a Lean toolchain round-trip.
- **A wrapper is not enforcement.** Every wiring item requires a *depth-2 live caller*
  plus a falsifiable test. The cautionary case is
  `crates/kiseki-gateway/src/native/lease_store.rs:244-261` — it calls the kernel, its
  only callers are its own unit tests, and its doc comment falsely claims it is on the
  write path.
- **Delete the allowlist line in the same commit as the wiring.** `kernel-coverage.py`
  fails on stale entries as well as new orphans.
- Per `.ghyll/instructions.md`: Critical/High findings close in-phase. No TODO/FIXME.

---

## Phase 18 — code-only wiring

**Crates**: `kiseki-advisory`, `kiseki-audit`, `kiseki-server`, `kiseki-control`,
`kiseki-log`, `kiseki-composition`, `kiseki-gateway`, `kiseki-client`, `kiseki-proto`
**Depends on**: nothing
**Zero receipt regenerations. Zero ADR dependencies.**

### 18a — detection correctness (0 Rust LOC)

Fix `kernel-coverage.py` on all four false-positive classes: bare path references
(`(?<=::)name\b` not followed by `(`); same-file callers (`referencing_fns(…, exclude=wpath)`
at `:142` excludes the wrapper's whole *file*, so exclude only its definition line);
framework entry points (tonic `#[async_trait]` service impls, axum handlers,
`fuser::Filesystem`, `openraft::RaftStorage`); and `#[no_mangle] pub extern "C"` exports
whose callers are out of tree by design (ADR-043). Treat `#[cfg(test)]`-gated regions as
non-production. Re-run `--update-allow`.

**Exit criteria**: 32 → 30 orphans with no Rust change; the two SPIFFE lines are gone
from `kernel-coverage-allow.txt`; the depth-2 report no longer names `process_ds_op`,
`precheck`, `put_object_stream`, or any `kiseki_ffi_*` export.

### 18b — documentation framing (docs only)

Add explicit `Proven` / `Enforced` columns to all 137 `enforcement-map.md` data rows,
defaulting both to `—`. The single "Enforcement point" column is what made the
conflation possible. (The row-by-row truth pass is Phase 22a.)

**Exit criteria**: no row can be read as a claim of enforcement without the column
saying so.

> **18a + 18b are two days, zero Rust, and after them every coverage number and every
> enforcement-map row means what it says. Do them before deciding whether to fund the
> rest.**

### 18c — advisory (`~270 LOC + 6 unit + 2 BDD`)

- **B5 / I-WA16** — `PrefetchBudget::cap()` (`kiseki-advisory/src/policy.rs:194-203`,
  truncate branch at `:196`) → `Result<u64, AdvisoryError>`. Add
  `AdvisoryError::HintTooLarge` at **proto code 18** (2..17 taken per `grpc.rs:67`;
  required by `specs/invariants.md:249` and `error-taxonomy.md:140`, exists only in
  `specs/architecture/data-models/advisory.rs:328`). Gate both wire paths:
  `grpc.rs:134` `process_client_message` and `stream.rs:132` `process_hint_json`.
  **`WorkloadPolicy` is entirely unreachable** (`policy.rs:390-401`; `new` called only
  from tests) — a real construction path from the control-plane policy fetch is required
  or this stays a depth-2 sham.
- **N10 / I-WA5** — add `k_anonymity_minimum` to `WorkloadPolicy` (today only in
  `data-models/advisory.rs:201-203`; zero `crates/` hits). Thread a policy arg into
  `TelemetryResponse::new` (`telemetry.rs:126`) and `is_low_k` (`:163`) — both currently
  take no policy, so both signatures change — and replace the `K_ANONYMITY_THRESHOLD`
  literals at `:136,:170` with `effective_k_threshold(policy.k)`.
- **`uniform_scope_error_code`** — widest blast radius here: every advisory lookup
  returning not-found *or* unauthorized must collapse to code `14`, across
  `grpc.rs:187-300` and `lookup.rs`. Needs a principal on the advisory service, which it
  has none of today.

### 18d — audit visibility and authorization (`~140 LOC + 4 unit + 2 BDD`) — **security**

`api_audit_query` (`kiseki-server/src/web/admin_extra.rs:2541`) and `fragment_audit_table`
(`:2806`) both build an `AuditQuery` from a `tenant` query param and return results with
**no authorization check at all**. Wire `include_in_tenant_export` and
`visible_in_cluster_admin_view` on both.

**N5 lands here and is the sharpest finding in the phase.**
`kiseki-control/src/iam.rs:138-149` `is_active` calls
`access_grant_is_active(status, true, …)` — the tenant-isolation conjunct **hardcoded**.
Its sibling `can_access` (`:154-164`) passes the real comparison. Both are dead. So
`is_active` is a *strictly weaker duplicate of a correct function on the public API of an
authorization type*. The fix is not to wire it: make it private and rename it
`grant_window_open` so its name stops implying authorization, and wire `can_access` as
the approval gate the two audit endpoints consult. One tranche closes N5, N6, and
un-dead-wrappers `is_same_tenant_u128` and `access_grant_is_active`.

### 18e — shard topology and log (`~110 LOC + 5 unit + 1 BDD`)

- **N1 / I-L15** — `openraft_store.rs:424` `append_delta`'s own docstring at `:422`
  says *"Pre-checks maintenance mode and key range"*. **There is no range check in the
  function.** Wire `key_in_shard_range_u64`, return `LogError::KeyOutOfRange`, fix the
  false docstring, and resolve the inclusive/half-open skew (`shard_topology.rs:205`
  routes last-shard-inclusive; `kiseki-log/src/store.rs:333` rejects half-open — the
  kernel already models both at `shard_topology_kernel.rs:104-108`).
- **`is_cross_shard_exdev`** — `composition.rs:2203,:3810` reimplement the EXDEV
  decision inline; `CompositionError` already has the variant.
- **`next_placement_backoff_secs`** — no backoff state exists; add
  `placement_backoff_secs` per shard with the `[7200, 86400]` envelope and the reset floor.
- **N3** — `select_min_leader_node` (`shard_topology.rs:120`) is a dead wrapper;
  `auto_split.rs:106` hardcodes `NodeId(1)`.

### 18f — BDD honesty, part (a) (`~120 LOC test-only`)

Rewrite `crates/kiseki-acceptance/tests/steps/drain_raft.rs:568-581` (and the identical
`:682`, `:789`): move the drive into a `#[when]` calling
`execute_drain(id, replacement, "operator", &mut adapter)`, and have the `Then` assert on
`adapter.voter_ids()` and the audit trail — **not on state the step itself wrote**. Stays
`@library`/MOCK, goes green on landing. Fix `operational.feature:119-120` prose (the
action lives in `then_operator_reruns`, `operational.rs:2464-2471`) and add the missing
assertion for "proceeds per the standard protocol", modelled on the observe-only `Then`
at `operational.rs:2497-2512`. Remove the false witness claims at `drain_raft.rs:425-450`
— they cite `record_voter_replaced` as the witness for a catch-up gate that is itself an
orphan. Delete the two fabricating steps at `advisory.rs:558-575`.

### 18g — native gateway contract (`~450 LOC + 10 unit + 3 BDD`)

`ServerImpl` (`crates/kiseki-gateway/src/native/server.rs`) is the single seam — it
already **owns** the state: `stream_caps` and `max_streams_per_tenant` (`:69-71`) are
`#[allow(dead_code)]` with a doc comment saying "Phase 4 wires this".

- **B6 / I-NG11** — new `ServerImpl::admit_stream(&self, org) -> Result<StreamGuard, Status>`,
  called by all five gRPC streaming handlers **before** staging allocation:
  `adapter.rs:76` `put_object_stream` (allocates at `:86`, grows unbounded at `:119`;
  `principal_from_request` already in hand at `:84`), `:167`, `:254`, `:344`, `:360`.
  **Drop the `cap == 0` sentinel** at `stream_slot.rs:52` and delete
  `cap_zero_means_unlimited` (`:155-165`) — `SatisfiesING11StreamCap` is a complete iff
  (`Spec.lean:71-72`), so `cap = 0 → reject` is already *required* by the frozen spec;
  teaching the kernel `max == 0 || active < max` would contradict it. Unify types (server
  `u64`, `cap_per_tenant` `usize`, kernel `u64`). Make `KISEKI_NATIVE_STREAM_CAP` actually
  read — nothing reads it today, and `runtime.rs:3498-3509` reuses the name for a 64 MiB
  message size. Emit `kiseki_native_stream_cap_rejected_total{tenant}`.
- **`classify_write_rpc_mode`** (ADR-042 §1, never implemented) — classify
  `payload_bytes` vs `inline_threshold_bytes` into unary/stream/multipart and route.
  `MAX_SINGLE_STREAM_BYTES` has zero non-kernel references today.
- **`trusted_compute_config_admissible`** — add `crypto_shred_policy` to `Namespace`
  (`kiseki-control/src/namespace.rs:19-32`) + proto + create/update validation.
- **N9 / `workflow_ref_write_policy_outcome`** — `required_for_writes` has zero repo
  occurrences; `mem_gateway.rs:2724-2758` buckets `{absent, valid, invalid}` and always
  accepts.
- **N8 / `lease_acquire_on_node_allowed`** — cheapest item in the tranche; all three
  inputs already in scope at `lease_store.rs:125-129`. Note it *relaxes* behaviour
  (production rejects every acquire while draining; the proof admits
  `ttl_ms <= quiesce_remaining_ms`). Liveness-only.

### 18h — client-side enforcement (`~450 LOC + 12 unit + 2 BDD`)

- **N2 / I-CC7** — `cache.rs:501-506` returns L1 with no check. `CacheL1` carries
  **neither** `shred_detected` **nor** `hash_verified_at_fetch`; both fields must be added,
  set at insert, and gated on L1 *and* L2 return paths. ADR-031 rev.
- **`shred_detection_latency_bound_ms`** — **at risk of a sham wiring.** This is a bound
  computation, not a gate. The only honest form: the key-health probe *scheduler* derives
  its interval from it, and the bound is exported as
  `kiseki_client_shred_detection_bound_ms`. "Compute and log" would pass depth 1 *and*
  depth 2 and enforce nothing. Flag explicitly for the auditor.
- **N13 / `staging_within_bounds`** — `staging.rs:89` `record_staged` performs no bounds
  check; make it `Result<(), ClientError>`.
- **`effective_inline_threshold_under_mbps`** — `shard_inline_threshold.rs:125-131` is a
  **byte-identical hand copy** and is live at `runtime.rs:1704`; all four args are in scope
  at `:127`. Replace the body with the kernel call. Then add the live per-shard MiB/s meter
  — `KISEKI_RAFT_INLINE_MBPS` is read nowhere in production today.
- **`should_refuse_skew_writes`** — a thin alias over `classify_skew_code`, which *is*
  wired (`clock_skew.rs:129`); `ClockSkewDetector::should_refuse_writes` (`:150`) duplicates
  it and is never constructed. `crates/kiseki-common/src/chaos.rs:28-31` already injects
  clock skew, which gives the BDD lever for free.
- **N15** — `ffi.rs:84-87` documents only `seed_addr` but `:127` writes `*handle_out`.
  Comment-only; **`ffi.rs` is not a kernel file, so no regen** (unlike N16).
- **`lift_removed_device_slot`** — deferred to 20a; it needs an evacuation path to exist.

**Phase 18 exit criteria**: 30 orphans → ~10; `make verify` and `make test-slow` green;
zero receipt regenerations; `git diff --quiet -- 'crates/*/src/*_kernel.rs'` holds across
every commit in the phase.

---

## Phase 19 — kernel-append batch

**Crates**: `kiseki-proto`, `kiseki-gateway`, `kiseki-client`, `kiseki-block`, `kiseki-audit`
**Depends on**: Phase 18a (so coverage reports the truth)
**The only receipt-regenerating phase. One serialized campaign, one person, one branch.**

20 of 24 units are `"scope": {"kind": "crate"}`, which auto-covers every body in the
target file — so appending costs **no** `request.json` / `batch.json` / `EXPECTED_UNITS`
change, but you are then *forced* to prove it. **Bodies are identified positionally as
`Captured.body_N` in source declaration order, so always append at EOF**; inserting
mid-file renumbers every later body and forces ~8 edits per later proof.

| Item | Unit | Work | Regen |
|---|---|---|---|
| **19a** append `inode_successor_exists` — **done 2026-12-20** | `inplace_native_gateway_kernel` | `~25 LOC Rust + ~170 LOC Lean` | ×1 |
| **19b** append `pnfs_fh_valid_on_ds_legacy_stripe` — **done 2026-12-20** | `inplace_pnfs_security_kernel` | `~70 LOC Rust + ~160 LOC Lean` | ×1 |
| **19c** kernel rustdoc truth pass — **done 2026-12-20** | `inplace_client_ffi_kernel`, `inplace_block_extent_kernel` | `~10 LOC`, doc only | ×2 |
| **19d** append `audit_consumer_is_registered` | `inplace_audit_policy_kernel` | `~15 LOC Rust + ~160 LOC Lean` | ×1 |

### 19a — S2 / I-NG22, the item that reconciles decisions 1 and 2

Do **not** change `next_monotonic_inode`'s signature — that would force editing the frozen
`SatisfiesING22NextInode` and rewriting `Proof.lean:990-1100` from a bare scalar to an
`Option` discrimination. Instead **append** `inode_successor_exists(last: u64) -> bool`
(`= last < u64::MAX`) at EOF of `crates/kiseki-proto/src/native_gateway_kernel.rs:186`.
The file has exactly 10 `pub const fn`, no private fns and no `cfg(test)`;
`next_monotonic_inode` is `body_7` (confirmed against `Proof.lean:1647`), so appending
makes the new fn `body_10` and leaves `body_0..body_9` untouched. The proof is a near-copy
of `stream_cap_proof` (`Proof.lean:336-399`) with one argument instead of two.

Production then does, at all three sites:

```rust
if !inode_successor_exists(self.next_ino.0) { return Err(libc::ENOSPC); }
let next = next_monotonic_inode(self.next_ino.0);
```

`crates/kiseki-client/src/fuse_fs.rs:521` (`create_apply_response`), `:652` (`mkdir_in`),
`:750` (`symlink_in`) — all three already return `Result<Ino, i32>`, so the errno fits
without signature changes. This **wires both orphans, weakens nothing, edits no frozen
predicate**, and makes the `else { 0 }` branch unreachable in production.

Add `≥2` boundary non-vacuity witnesses including `last = u64Max`, and bump `Spec.lean:3`
"10/10 bodies" → 11/11 plus `verification/README.md:66` "(10 fns)" → 11.

### 19b — N12 / I-PN1

Append `pnfs_fh_valid_on_ds_legacy_stripe` (3 conjuncts) to
`crates/kiseki-gateway/src/pnfs_security_kernel.rs`. **Do not rename the existing
`pnfs_fh_valid_on_ds`** — it already *is* the whole-segment rule (`:90-98`, 4 conjuncts);
renaming changes `idFhValid`'s `rust-path-v1::` string for zero behavioural gain. Clarify
its rustdoc instead (in this phase, since it costs the same regen).

Wire both into `pnfs_ds_server.rs:434-470` `op_putfh`, which currently reimplements three
conjuncts inline and never consults `stripe_index`. **Mandate one
`fn fh_shape(&PnfsFileHandle) -> FhShape` helper** consumed by all three sites (PUTFH
`:434`, READ `:503`, WRITE `:590`) so there is one classification rather than three
independent `== 0` comparisons that can drift — otherwise a legacy FH can pass
`..._legacy_stripe` and then be read with whole-segment offset math. `DsContext.stripe_size_bytes`
is read only in the `else` arms (`:506`, `:592`), which is correct. Not exploitable today:
`stripe_index` is inside the MAC payload (`pnfs.rs:240,247`) and issuance only emits 0
(`pnfs.rs:775`).

Also wire `node_eligible_for_new_layout` into `LayoutManager::layout_get` (`pnfs.rs:681`)
in this tranche to share the regen — it needs per-node `NodeState` and the namespace
`active_node_set` to reach the gateway, which 20a/20d provide; if they haven't landed,
defer this one item to 20d.

### 19e — escalation (no code) — filed 2026-12-20 as `specs/escalations/2026-12-20-ing22-spec-echo-and-unwitnessed-boundaries.md`

File `specs/escalations/2026-12-12-ing22-spec-echo-and-unwitnessed-boundaries.md`:
(a) `SatisfiesING22NextInode`'s boundary conjunct is an echo of the implementation and its
only witness is `100 101` (`Spec.lean:131`) — it never exercises `last = u64Max`;
(b) `SatisfiesING11StreamCap`'s only witness is `255 256`, so the `cap = 0` boundary is
also unwitnessed; (c) I-NG22's persisted per-namespace counter in the redb `meta` table,
`Unauthenticated{inode_orphaned}` and `kiseki_native_handle_orphaned_inode_total{tenant}`
(`specs/invariants.md:344`) remain unbuilt — the overflow fix is the small half. Do not
silently absorb (c) into 19a.

**Phase 19 exit criteria**: `make verify-lean` green with `EXPECTED_UNITS=24` unchanged,
5 regenerated receipts committed, `0 sorry`, `taint_reasons: []`, and all 5 source digests
matching the working tree.

---

## Phase 20 — the four open ADRs

**Depends on**: Phase 19 (19d gates 20c). 20a, 20c, 20d are mutually independent — three
implementers. **20b must start first**: it is the long pole, the only one with a
hot-metadata-path format change, and 21a + N7 both depend on it.

Resolve each ADR's open questions in a rev 2 **before** the first commit. Answers fixed by
decisions 4–7 above; the remainder:

| ADR | Open question | Answer |
|---|---|---|
| 050 | `chunk_count` per-device or per-(device,pool)? | **`fragment_count` per device** — EC fragments from one chunk land on several devices. Rename as the ADR itself suspects. |
| 050 | Is `Removed` terminal? | Terminal. Re-admission is a new `DeviceEntry`. |
| 051 | Hold check in `can_gc_chunk_with_hold`, or a new conjunct? | **Neither** — decision 2 forbids editing the frozen predicate. Interim: ADR-051 alternative C (refuse GC while *any* hold exists anywhere) in Phase 20b, which is one line and strictly safe; full attribution follows in the same phase. |
| 052 | Does `audit_consumer_allows_delta_gc` need an "is registered at all" conjunct? | **Do not weaken it** — append `audit_consumer_is_registered` as a separate predicate in 19d. |
| 052 | Per-shard or global audit watermark? | Per-shard — the delta log is per-shard. |
| 052 | `Option<SequenceNumber>` for events with no delta? | Events with no delta must not block the watermark; order them at the highest contiguous persisted seq. |
| 053 | `replication_progress` on the membership adapter, or a separate trait? | On the adapter — keeps the drain orchestrator's dependency surface to one trait. |
| 053 | Catch-up timeout: abort or operator override? | **Abort.** Proceeding re-introduces exactly the risk the gate prevents. |

- **20a — ADR-050 device lifecycle** (`~700 LOC + 15 unit + 4 BDD + 1 e2e`). Closes **B1**;
  wires `can_remove_device_state` (depth-2 at `evacuation.rs:41`) and
  `lift_removed_device_slot`. Today `storage_admin.rs:598-608` checks only
  `device_id.is_empty()` and then strips the device from its pool with no `DeviceState` and
  no fragment-count check.
- **20b — ADR-051 chunk→namespace attribution** (`~900 LOC + 20 unit + 4 BDD + 2 e2e`).
  Closes **B2**; wires `can_gc_chunk_with_hold`. New redb table
  `chunk_refs: chunk_id → Set<NamespaceId>` per decision 7. `SetRetentionHold` fails closed
  per decision 6.
- **20c — ADR-009 Amendment (2026-12-13): audit as delta-GC floor** (`~600 LOC + 15 unit + 3 BDD`). Closes **B3**;
  wires `audit_consumer_allows_delta_gc` and `is_delta_gc_eligible`. `"audit"` is a
  watermark key only in a `#[cfg(test)]` fixture (`raft_shard_store.rs:2363`) today.
- **20d — ADR-035 Amendment (2026-12-13): drain execution** (`~750 LOC + 18 unit + 5 BDD + 1 e2e`). Closes **B4**;
  wires `can_promote_caught_up_learner` between `node_lifecycle.rs:501` and `:502`. Adds
  `RaftMembershipAdapter::replication_progress` (the trait at
  `kiseki-common/src/raft_adapter.rs:39-54` has `add_learner`/`replace_voter`/`voter_ids`
  only and **no production impl**) plus a production adapter in `kiseki-raft`. Per decision
  4, drain state moves to control-plane Raft. Delivers 18f part (b) and replaces
  `admin_extra.rs:3187-3215`'s `"not_performed": ["shard_migration","raft_voter_replacement"]`
  self-report.

---

## Phase 21 — new ADRs and completions

| Phase | ADR | Why new | Size |
|---|---|---|---|
| **21a** | **ADR-055** key-epoch retention window and crypto-shred fence | `min_retained_epoch`/`shredded_before_epoch` have zero occurrences; production admits by set membership (`kiseki-crypto/src/keys.rs:146`). Replacing that with an ordered window is a durability/format change, so it fits neither ADR-014 nor ADR-028. Depends on 20b for the hold-release input. Also closes **N7**: `check_shred_allowed` (`shred.rs:56`) is test-only while `api_keys_shred` (`admin_extra.rs:2933`) emits a force-override and returns 200. `Namespace.compliance_tags` (`namespace.rs:29`) is the ready-made input. | `~400 LOC + 10 unit + 2 BDD` |
| **21b** | **ADR-056** binding-agnostic attestation seam | ADR-042 §2.4.2 specifies the *policy* completely, but `build-phases.md` phase 10 requires Slingshot+Cassini or RoCE **hardware**, so as specified `cxi_pre_decode_dos_admitted` is unwireable and un-BDD-testable in CI. ADR-056 adds `CxiAttestationEnvelope::decode_checked(bytes, &Limiter)` calling the kernel **before** postcard decode, hooked into the TCP-framed listener behind `KISEKI_NATIVE_ATTESTATION=on`. cxi inherits it when hardware arrives. | `~550 LOC + 12 unit + 2 BDD` |
| **21c** | **ADR-054** shard and fragment migration during drain | ADR-035 §Consequences explicitly scopes data movement out. In scope per decision 5 — and it is what makes `migration_within_concurrency_cap` honestly wirable. Pre-wiring the cap against a loop that moves nothing is literally the rejected alternative A of the deleted ADR-053. | `~1 200 LOC + 25 unit + 5 BDD + 2 e2e` |
| **21d** | **ADR-034** merge-admission scanner (completion, no new ADR) | Closes **N4**; wires `can_merge_adjacent_shards` and `combined_under_quarter_ceiling`. `merge.rs:110-138` checks adjacency + not-busy only; `check_merge_ratio` (`:275`) has zero production callers. Needs a per-shard throughput meter — `should_split_3d` concedes this today by passing literal `0, 0` at `split.rs:46-47`. | `~320 LOC + 6 unit + 2 BDD` |

Amendments, not new ADRs: **ADR-042 rev** (name `ServerImpl` as the tiering enforcement
point; add `crypto_shred_policy` to the §8 namespace config; add `required_for_writes`),
**ADR-031 rev** (the two `CacheL1` entry fields + probe interval).

**~~ADR hygiene, blocking 20a~~ — resolved 2026-12-12, and this paragraph
was stale for a day.** The duplicate ADR-049 was real when written and was
fixed by commit `89da90d` ("docs: resolve the duplicate ADR-049 and
ADR-040's unexpanded placeholder"); the survey now lives at
`specs/implementation/adr-049-bdd-impact-survey.md` and records the
relocation in its own header. **Nothing blocks 20a on numbering.**

Two things worth noting rather than just deleting the paragraph:

1. **This file already said so**, at the status row 333 lines above —
   *"ADR hygiene (duplicate 049, ADR-040 `${THIS_COMMIT}`) | **landed**"*.
   The document contradicted itself, and the stale half is the one that
   got read and repeated.
2. **A gitignored worktree kept the ghost alive.**
   `.claude/worktrees/wf_a92b06f0-088-1/` — a June 11 snapshot, 21 MB,
   broken `.git` pointer — still held the pre-relocation copy at the old
   `adr/` path. Of its 1 121 files that was the only one absent from the
   repo. Any search not excluding gitignored paths read it as a second
   ADR-049. Deleted 2026-12-13.

Counts as of 2026-12-13: **52** ADRs, `specs/architecture/adr/` and the
`docs/decisions/adr/` mirror agreeing at 52, after ADR-052 and ADR-053
were deleted as duplicates.

---

## Phase 22 — gates and ground truth

### 22a — enforcement-map and `verification/README.md` truth pass (D1/D2, docs only)

- **11 rows cite a `control/pkg/...` Go tree that does not exist** —
  `enforcement-map.md` lines 75, 77, 92, 97, 114, 121, 122, 155, 174, 179, 184. Rewrite
  against real symbols or mark UNBUILT.
- **~15 phantom symbols**: `rebuild_view`, `encrypt_chunk` (real API `ChunkCipher::seal`),
  `crypto_shred` (real name `shred_tenant`, different crate), the `kiseki-keyserver`
  binary, `CachedTenantKey`, `DrainNode`/`CancelDrain` RPCs (drain is HTTP-only),
  `trigger_transfer_leader()`, `GetNamespaceShardMap`, the whole `LayoutManagerOps` trait,
  `pnfs_topology_event_lag_total`, `RAFT_INLINE_MBPS` (an env var).
- **Aspirational prose in the present tense**: the I-L12 row says it "Replaces
  `auto_split.rs:107`" for work never done. Audit every "Replaces" row for the same error.
- **`verification/README.md`: ≥24 misattributed invariant IDs.** Row 23 (`:66`) claims
  `I-NG1..I-NG17` where `Spec.lean:3-15` covers the non-contiguous
  `{NG6c,9,11,12,14,18,19,22,24,26,28}` — wrong in both directions. Row 15 claims
  `I-K1..I-K8` where I-K1 is client-side encryption and cannot be a scalar predicate. Rows
  21 and 14 claim IDs that are entirely absent. **Row 12's `max(4, ceil(1.5*N))` is wrong**
  — `compute_initial_shards_u32` computes `max(min(multiplier*N, cap), floor)` with an
  integer multiplier (default 3, `shard_topology.rs:40`).
  **Enforce the rule with a ~40-line script in `make verify`**: every claimed invariant ID
  must appear in the unit's `Spec.lean` or its target `.rs`.
- **Recompute `CLAUDE.md`'s "covering all 19 invariant families"** — it rests on the bad
  attributions. State the real number.

### 22b — make the depth-2 check gating (`~120 LOC Python`)

**Depends on**: Phase 19 complete. Cannot be gated as currently written — ~20 of the 53
findings are false positives across the four classes 18a fixes.

Replace fixed depth-2 with **reachability to a declared root set**: `fn main`,
`pub extern "C" fn`, framework-trait impl methods, and the `pub` surface of library crates
`kiseki-server` links. Credit same-file calls. Widen `src_files()` (`kernel-coverage.py:72`,
globs `crates/*/src/**` only) so test-only callers are *named* rather than vanishing.
Report three buckets: **unreachable** (gate on this), **reachable only from tests** (report
loudly — `view_pin_kernel::clamp_pin_ttl_ms` is this class, and it is the I-V4 "no pin
reaper" finding `enforcement-map.md:84` already records), and **reachable from a root**.

Gate with its own **shrink-only** allowlist mirroring `kernel-coverage-allow.txt`'s
discipline — new entries fail, stale entries also fail. Not a hard zero: hard zero only
after 20a–20d, because B1, B2, N5 and I-V4 are all depth-2 cases that need the ADR
subsystems.

**Add in the same change — a non-vacuity-witness boundary check.** A script that flags any
`Satisfies*` predicate whose witness set never exercises a `u64Max`, `0`, or equality
boundary mentioned in its own body **would have caught S2 before the spec froze**, and it
will catch the next one. This is the cheapest available defence against the entire failure
mode.

### 22c — the 117-row audit (read-only; starts at Phase 18)

Per decision 3 remediation stays sequenced behind the evidenced findings. But the
*measurement* should start now, and the distinction matters: the audit is **read-only**, so
it competes with implementation for neither merge conflicts nor CI.

The 2026-12-11 pass deep-read 40 of 137 rows and found **19 not enforced (47.5%)**, of which
four were shipping blockers. Extrapolated, the 117 unread rows hold roughly **50 more
non-enforcement findings**. This is therefore not a cleanup phase — it is a **discovery
phase that will change this plan's scope by a factor currently unbounded**. Running it from
Phase 18 costs one auditor and buys the scope number *before* three implementers are
committed to Phase 20; running it last means discovering a fifth blocker after ADR-050..053
have shipped.

Structure as the previous pass did: N rows deep-read per week, output appended to
`enforcement-map.md`'s verified-status table, blockers escalated immediately.

### Inspection before starting (2026-12-13) — the baseline was wrong in four ways

This plan quotes **three different counts** for the document 22c audits — "128
rows" (Context), "137 data rows" (18b's description), "117 rows" (18b's landed
row). None is today's number. Measured against
`specs/architecture/enforcement-map.md` on 2026-12-13:

| Quantity | Measured | Note |
|---|---|---|
| Family-table data rows | **118** | lines 165–369, the 19 per-family tables |
| Rows with an `Enforced` verdict | **12** → **18** after the first tranche | and **every one is negative** |
| Rows with no `Enforced` verdict | **106** → **100** after the first tranche | ← the real 22c backlog |
| Rows with a `Proven` entry | 73 | matches 18b |
| Rows in the `Verified enforcement status` table | **11** | 6 UNBUILT, 3 PARTIAL, 2 DIVERGENT |
| Malformed rows (wrong column count) | **1, now fixed** | `workflow_ref header carriage` kept 3 cells through 18b's migration, so it was invisible to any column-aware check |

Four corrections that change how 22c should run:

1. **The backlog is 106, not 117.** Not a rounding difference: 12 rows already
   carry a verdict, and the document has changed shape since the plan was
   written.

2. **Not one row in the document is marked `ENFORCED`.** All 12 verdicts are
   UNBUILT, PARTIAL or DIVERGENT. This is *not* the same as a 100 % failure
   rate — the 2026-12-11 pass deep-read **40** rows and found **19** not
   enforced (the 47.5 % base rate), but only the 11 clearest were tabled. The
   21 rows that were fine were never recorded as fine. The `ENFORCED` status
   **is** defined (`enforcement-map.md:90`) — it has simply never been used.
   **So a reader cannot distinguish "checked and enforced" from "never
   checked": both read as `—`.** 22c must therefore record positives as it
   goes, not only findings. An audit that writes down only what it broke
   leaves its own output with the defect it exists to find.

3. **~8 findings are already known and never transcribed.** The 2026-12-11 pass
   named I-T2, I-D2, I-A6, I-V4, I-L6/I-L11 and I-N1/I-N5 as not enforced
   beyond the 11 it tabled. Three were spot-checked today and all three still
   hold, two days and two landed tranches later:
   - **I-T2** — `check_quota_consumption` (`kiseki-control/src/tenant.rs:125`)
     still has **zero callers**. Worth stating precisely: it has no hits under
     `verification/`, so this is specified-but-unenforced, not
     proven-but-unenforced.
   - **I-V4** — `expire_pins` (`kiseki-view/src/view.rs:92`, impl `:328`) is
     called only from `kiseki-acceptance/tests/steps/view.rs`. Still no pin
     reaper.
   - **I-D2** — `DeviceStateTransition` is still constructed only at
     `device.rs:313`, past the `#[cfg(test)]` boundary at `:233`.
   Transcribing these costs minutes and stops them being rediscovered a third
   time.

4. **22a's phantom-Go-tree fix is already done in the family tables.** Zero
   `control/pkg` or `control/cmd` citations survive past line 164; the 10
   corrections are recorded in the second table of the verified-status section.
   22c should not re-litigate them.

**Revised sizing**: 100 remaining rows × 30–45 min ≈ **53–80 hours ≈ 2–3 weeks**, plus
unbounded remediation. Unchanged in character: at the measured 47.5 % base rate
the 100 unread rows hold roughly **47 more non-enforcement findings**, which is
still the number that decides whether Phase 20 should be funded before it
arrives.

---

## Sequencing

```
  Phase 18 — code-only wiring  (0 regens, 0 ADR deps)
  ┌──────────────────────────────────────────────────────────────┐
  │ 18a detection fix ─┐                                         │
  │ 18b doc framing ───┤ 2 days, zero Rust, ship first           │
  │ 18c advisory       │                                         │
  │ 18d audit authz ───┤ security — N5/N6                        │
  │ 18e shard/log      │  five crates, no shared files:          │
  │ 18f BDD honesty(a) │  five implementers in parallel          │
  │ 18g native gateway │                                         │
  │ 18h client-side ───┘                                         │
  └─────────────────────────┬────────────────────────────────────┘
                            │  30 orphans → ~10
                            ▼
  Phase 19 — kernel appends   ◄── ONE Lean campaign, one person, 5 regens
  ┌──────────────────────────────────────────────────────────────┐
  │ 19a inode_successor_exists   19c kernel rustdoc truth         │
  │ 19b pnfs legacy_stripe       19d audit_consumer_is_registered │
  │ 19e escalation (S2 + unwitnessed boundaries)                  │
  └─────────────────────────┬────────────────────────────────────┘
         ┌──────────────────┼──────────────┬──────────────────┐
         ▼                  ▼              ▼                  ▼
   20b ADR-051        20a ADR-050    20c ADR-052        20d ADR-053
   retention (B2)     device (B1)    audit GC (B3)      drain (B4)
   START FIRST                       needs 19d          + 18f(b)
   long pole                                                   │
         │                                                     │
         ▼                                                     ▼
   21a ADR-055 epoch fence + N7                 21c ADR-054 fragment migration
   21b ADR-056 attestation seam                 21d ADR-034 merge scanner
                            │
                            ▼
  Phase 22 — gates and ground truth
  ┌──────────────────────────────────────────────────────────────┐
  │ 22a enforcement-map + README truth pass                       │
  │ 22b depth-2 → root-reachability, GATING + boundary-witness chk │
  │ 22c the 117-row audit  ◄── runs in parallel from Phase 18      │
  └──────────────────────────────────────────────────────────────┘
```

**Parallelism**: 18c/18d/18e/18g/18h touch five different crates and share no files — five
implementers concurrent; only constraint is 18d before 18b's I-A2/I-A3 rows flip. Phase 19
must be serialized to one person (four units, five receipts, `EXPECTED_UNITS` pinned
exactly — two people regenerating the same unit is the failure mode). 20a/20c/20d are
independent; 20b starts first. 21c is the only item deferrable indefinitely, and its
allowlist entry can honestly carry `# blocked: ADR-054`.

---

## Verification

Gates exactly as the Makefile defines them: `make verify` = fmt-check + clippy + Tier 1 +
`arch-check` + `kernel-coverage` (`Makefile:242-244`); `make verify-lean` = 24 Anneal units
+ 24 protocol theorems (`:191`); `make test-slow` = Tier 1 + slow unit + full BDD (`:179`);
`make test-full` = Tier 2 + Python e2e via docker compose (`:184`).

| Tranche | Gates | Regen |
|---|---|---|
| 18a | `make verify` (`kernel-coverage` is the subject) | no |
| 18b, 22a | none (docs) | no |
| 18c–18g | `make verify`; `make test-slow` pre-PR | no |
| 18h | + `make test-full` pre-merge (cache/staging need the e2e client) | no |
| **19a–19d** | `make verify` **and `make verify-lean`** | **yes — 5 units** |
| 20a–20d, 21a–21d | all four tiers | no |
| 22b | `make verify` (the gate becomes part of it) | no |

### BDD scenarios to add

Depth requirement: `@integration` requires NETWORK depth — *killing the server process
must make the step fail* (`.claude/roles/auditor.md:13-24`). Two templates do the heavy
lifting:

- **Metrics-delta** (`multi_node.rs:1493-1533`) — baseline a Prometheus counter before the
  `When`, scrape `/metrics` after, assert the **delta**. This is the only way to prove a new
  code path actually executed rather than some other path rejecting first. Use it for every
  newly-wired gate.
- **Refusal** (`multi_node_admin.rs:344-390`) — real RPC; the `Ok` arm panics naming *what
  guarantee was silently lost*; the `Err` arm asserts the `tonic::Code` **plus one minimal
  discriminating substring**, never the full message.

| For | Scenario |
|---|---|
| 18c | **New** `@library`: "PrefetchHint above the tuple cap is rejected, not truncated" — 4097 tuples over the real wire; assert `HintAck.outcome == Throttled` **and** `error.code == 18`. **New**: "k_anonymity_minimum = 8 suppresses a 6-neighbour aggregate" — the only test that distinguishes `effective_k_threshold(policy.k)` from the `5` literal. |
| 18d | **New** `@integration`: "cluster-admin audit query does not return tenant-scoped events" — real `GET /api/audit?tenant=<other-org>` via `NodeHandle::admin_url()`; assert 403 or empty **and** that a same-tenant query on the same node returns ≥1 event, so an always-empty bug fails. **New**: "tenant audit export excludes other tenants' events" on `acquire_cluster_3_mtls()`. |
| 18e | **New** `@integration`: "AppendDelta with an out-of-range hashed_key is refused" — assert `InvalidArgument` + `KeyOutOfRange`, **and** a `kiseki_log_key_out_of_range_total` delta. |
| 18g | **New** `@integration`: "stream cap rejects before staging allocation" — `KISEKI_NATIVE_STREAM_CAP=2`, three concurrent `put_object_stream`s; assert the third gets `ResourceExhausted` + `stream cap`, **a +1 counter delta**, **and** that the staging-bytes gauge did not grow — the "before allocation" half a status code cannot see. **New**: "cap of 0 rejects every stream" — the boundary the frozen spec requires and the current sentinel inverts. **New**: "TrustedCompute namespace without `crypto_shred_policy=best_effort` is refused at create". |
| 18h | **New** `@integration`: "post-shred L1 hit is not served" — read (populates L1), shred the tenant key, read again, assert refusal. Needs `KISEKI_ENABLE_TEST_KNOBS=1` + a knob to force the key-health probe. **New**: "staging beyond `max_files` is refused". |
| 19 | **New** `@integration`: "inode exhaustion returns ENOSPC, not inode 0" — a knob seeds `next_ino = u64::MAX`, then `create`; assert the errno **and** that no inode-2 collision appears in a later `lookup`. **New**: "legacy `stripe_index` FH is accepted on the legacy path and whole-segment FHs are not read with stripe offsets", extending the `pnfs_ds_server.rs:1138-1158` fixture. |
| 20a | "RemoveDevice on a Healthy device holding fragments is refused" + ADR-050's own required "fragment_count matches a full scan" counter-drift guard. |
| 20b | "GC does not reclaim a refcount-0 chunk in a held namespace" — set a hold, force a GC pass via knob, assert the chunk still reads, assert a `kiseki_chunk_gc_held_skipped_total` delta. |
| 20c | "AdvanceWatermark does not truncate past a lagging audit consumer" — stall the exporter, advance the hydrator, assert the deltas survive. |
| 20d | "POST /api/drain migrates voters off the node" on `acquire_cluster_6()`, polling the per-shard leader endpoint until the target is absent from every voter set. **Plus** "promotion waits for learner catch-up": knob-stall the learner's apply, assert the drain **aborts** rather than promoting. |

### Definition of done

`verification/kernel-coverage-allow.txt` is deleted (or contains only entries annotated
with a blocking ADR); the depth-2 root-reachability check is gating; every
`enforcement-map.md` row carries a `Proven`/`Enforced` verdict backed by a read; `make
verify-lean` green at `EXPECTED_UNITS=24`; the four ADRs are `Accepted`; and root
`CLAUDE.md`'s counts are recomputed from reality.

---

## Sizing, and an honest verdict

| Phase | Size | Person-days |
|---|---|---|
| 18 | ~1 560 LOC + ~37 unit + ~10 BDD | ~34 (≈9 calendar days at 4–5 implementers) |
| 19 | ~120 LOC Rust + ~490 LOC Lean + 5 regens | ~12, serialized, one person |
| 20a/20b/20c/20d | ~2 950 LOC + 68 unit + 16 BDD + 4 e2e | 75–95 |
| 21a/21b/21c/21d | ~2 470 LOC + 53 unit + 11 BDD + 2 e2e | 62–77 |
| 22a/22b/22c | ~120 LOC Python + docs + audit | 28 (+ unbounded remediation) |
| **Total** | **~7 900 LOC Rust + ~490 LOC Lean + ~175 unit + ~40 BDD + ~6 e2e** | **~230–280 ≈ 11–14 engineer-months** |

With 4 implementers + 1 auditor and the parallelism above: **5–7 calendar months**, and
that excludes remediating the ~50 findings 22c will produce.

**This is a multi-month programme, not one effort, and the estimate is a floor** for three
structural reasons:

1. **20b is a persistence-format change in the hottest metadata path.** Its own ADR calls
   the attribution mechanism "the main implementation cost and the main design risk". The
   comparable change in this repo — ADR-040 — took two revisions and an adversary review
   that produced 3 Critical + 4 High findings. Budget a rev 2 and a review cycle.
2. **Phase 18 is labelled wiring, but half of it is feature-building.**
   `required_for_writes`, `k_anonymity_minimum`, `crypto_shred_policy`, the two `CacheL1`
   fields, the MiB/s meter, the skew monitor and a real `WorkloadPolicy` construction path
   do not exist — each crosses proto, control plane and a data-path crate. "Just wire it" is
   accurate for exactly five of the 30 orphans: `lease_acquire_on_node_allowed`,
   `is_cross_shard_exdev`, `key_in_shard_range_u64`, `effective_inline_threshold_under_mbps`,
   and `node_eligible_for_new_layout`.
3. **The 47.5% non-enforcement rate on sampled rows is a measurement, not a guess.** If it
   holds across the other 117, the work above is roughly **half** the total programme — and
   you will not know until 22c runs, which is the argument for starting it at Phase 18.

The genuinely cheap, genuinely high-value slice is **18a + 18b**: two days, zero Rust, and
after them every coverage number and every enforcement-map row means what it says. Worth
doing before deciding whether to fund the rest.

---

## Phase 17.9 — the CI lane had to work first (2026-12-12)

Unplanned, and it preceded everything above: the plan assumed a working Tier 2
lane to verify against, and there wasn't one. `bdd.yml` ran for 185 minutes
before being cancelled. Three independent defects, in increasing order of
seriousness:

### 1. No workflow job had a time bound

`bdd.yml` had no `timeout-minutes` on either job, so a wedged run squatted
toward GitHub's 360-minute default. The same defect existed on 22 of 25 jobs
across all seven workflows — only `ci.yml::bdd-smoke` was bounded, and only
because a 62-minute hang had already forced it. Every job now carries a bound
sized at 3–4× its observed duration (measured from the last successful run of
each workflow, not guessed). `release.yml::feature-matrix` is a reusable-workflow
call, which GitHub does not allow `timeout-minutes` on; it is bounded
transitively by `feature-matrix.yml::feature-check`.

### 2. The harness polled dead servers, then retried the boot forever

Two compounding bugs in `cluster_harness.rs`:

- **`wait_for_admin` never checked child liveness.** It polled `/health` for a
  fixed 180 s. A server that crashed during startup was polled for the full
  three minutes while sitting unreaped as a zombie — the harness waiting for a
  corpse to answer HTTP. It now checks `try_wait()` each iteration and fails
  immediately, reporting the exit status and a tail of the child's log.
- **`OnceCell::get_or_try_init` does not cache errors.** On `Err` the cell stays
  uninitialised, so *every subsequent scenario* re-attempted the whole boot. The
  cost was `scenarios × nodes × 180 s` with no upper bound. The singletons now
  hold a `Result` and report one failed boot once.

Together these are the mechanism behind the 185-minute run. Neither is
flakiness; both are unbounded retry around a deterministic failure.

Also fixed: cluster *boots* are now serialized across singletons by a single
`BOOT_LOCK`. Nothing previously stopped the 3-, 6- and 20-node singletons
booting at once, spawning 29 `kiseki-server` processes concurrently under
`max_concurrent_scenarios(4)`. That is the cause the `@flaky` tag on the 6-node
EC scenario names in its own comment.

### 3. The product defect all of this was hiding — ADR-049 tier resolution

Escalated in `specs/escalations/2026-12-12-adr049-tier-resolver-picks-unusable-mounts.md`.

`PlacementPolicy::built_in_default()` orders the `SmallObject` tier
`Tag("fast-small")`, `Class(Nvme)`, `Class(Ssd)`, `DataDir`. Discovery
inventories every real mount, so on any host with an NVMe root filesystem — dev
boxes and GitHub runners both — `/` matches `Class(Nvme)` and beats
`DeviceMatcher::DataDir`. The runtime then opened fjall at `/kiseki/small-object`
and the node died `EACCES` during startup.

**The docker e2e lane runs as uid 0, where `/kiseki` is creatable, so it stayed
green.** The lane that caught this was read as flaky BDD for weeks. Discovery now
skips mounts the process cannot write to, which is what `PolicyMode::BestEffort`
already promised. Two residual design questions are in the escalation; the
serious one is that the reference docker deployment writes inline-object data
into the container layer instead of the mounted volume, so it does not survive
container replacement.

### Lesson for the rest of this plan

This is the same failure mode the programme exists to fix, one level up. A green
`@integration` lane was not evidence the integration paths worked — the
scenarios were dying at `Background` and the suite was reporting it as a pass.
**`tested ≠ exercised` applies to the test harness itself**, and the sibling of
"a wrapper is not enforcement" is "a green scenario is not a run".

Concretely, two honesty gates landed with this work:

- `fail_on_skipped()` on the runner — an undefined or skipped step is now a
  failure. It immediately exposed 20 `native-gateway.feature` scenarios with no
  step implementations, which the cluster-boot failure had been masking (they
  died at `Background` before ever reaching an undefined step, so an earlier
  survey wrongly concluded `device-inventory.feature` held the only ones).
- 11 step patterns in `small_file.rs` / `operational.rs` matched
  `small/objects.redb` while the feature text had been reworded to
  `small/objects (fjall, ADR-022 rev-5)` by the ADR-022 rev-5 migration. Those
  scenarios had silently matched nothing since. Patterns restored.

A static feature↔step drift checker was considered as a `make verify` gate and
rejected: a prototype produced false positives on escaped quotes and non-ASCII
step text, and `fail_on_skipped()` already catches the same class
authoritatively in the lane that actually runs the steps.

### 4. Test ports were allocated inside the kernel's ephemeral range

`PortReservation::allocate` bound `127.0.0.1:0` seven times per node, held the
listeners, then released them immediately before spawning the child. Its doc
comment claimed the release-to-bind window was "microseconds" and that
concurrent reservations "never collide". Both claims were wrong in the way that
mattered:

- `:0` allocates from `ip_local_port_range` (32768-60999 on stock Linux), and a
  released port returns straight to that pool.
- The child does not bind all seven ports at once; it binds them progressively
  through startup, so the NFS and native listeners are still unbound a second or
  more after release. Throughout that second the harness is polling `/health`
  and opening gRPC channels, each consuming an ephemeral port.

The kernel would hand a just-released reservation to one of those outgoing
connections; the server then died `EADDRINUSE` (observed on port 37817, inside
the ephemeral range), and with a peer dead the cluster never elected a leader.
All 13 "3-node cluster has no elected leader" failures were this, one step
removed. Reservations now come from a band below the ephemeral floor
(20000-32700) that the kernel never auto-assigns.

One caution for anyone revisiting this: the first version of the fix seeded its
walk cursor from the PID **on every call**, so each reservation restarted at the
same base. Because a just-released port is not yet bound by the node spawning on
it, the next reservation handed out the same port, two children raced, and the
S3 listener lost and panicked (`s3_server.rs:1440`), aborting the node. That
made things strictly worse than `:0` (35 failures → 48, with `SIGABRT`). The
cursor must be process-global and monotonic so every reservation gets a disjoint
window.

### Remaining, not fixed here — hardcoded listener ports

`runtime.rs:3449` registers the native TCP-framed probe at a literal
`0.0.0.0:9103`, and the advisory stream server takes a literal `9102`. Neither
is configurable, so on one host every node after the first starts with **no
TCP-framed native listener and no advisory stream** — 86 `EADDRINUSE` lines
across the run are almost entirely these two. It is non-fatal and the `@native`
scenarios only exercise node 1, so it does not block CI.

It is still worth closing, for two reasons. A Kiseki node cannot be co-located
with another on one host, which the GCP perf profiles and any future
single-host multi-node deployment would hit. And the comment directly above
`TcpFramedProbe::new("0.0.0.0:9103")` records this *same bug class* biting on the
2026-05-07 GCP run — where ADR-042 §2.2's specified 9101 collided with ADR-021's
advisory listener and "the advisory listener won the race and TCP-framed exited
with EADDRINUSE". The response then was to move to a different hardcoded port
rather than make it configurable, which is why it recurred. Fixing it properly
means an env knob per listener (defaulting to today's values) plus two more
entries in `ServerPorts`. Folded into Phase 18g, which already touches the
native gateway's listener setup.

### Result

| Run | Scenarios | Passed | Failed | Notes |
|---|---|---|---|---|
| Before | — | — | — | suite never completed; 185-minute CI run cancelled |
| After harness + ADR-049 fixes | 389 | 354 | 35 | completes; 13 port collisions + 22 undefined steps |
| After the bad port fix | 389 | 341 | 48 | regression — PID-seeded cursor, `SIGABRT` |
| After the monotonic cursor | 389 | 367 | 22 | 0 bind failures, 0 retries used, all 22 are undefined steps |
| After deferring the 22 | 367 | **367** | **0** | 2847/2847 steps, exit 0; the 22 are `@deferred-feature` contract pins |

The `@flaky` scenarios passed without consuming a retry in the final run, which
is consistent with port contention having been their actual cause. The tags are
left in place: one green run is not enough evidence to remove a flake tag, and
removing them should wait for a few consecutive green nightlies.

---

## Phase 18d — audit visibility and authorization (landed 2026-12-12)

Three of the tranche's four premises were wrong. Recording them because
the same errors are likely in the tranches not yet read.

### The plan's wiring target was tautological

18d said to "wire `include_in_tenant_export` and `visible_in_cluster_admin_view`
on both" audit endpoints. Inside one node that is a sham: `AuditLog::append`
derives the shard key from `event.tenant_id` (`store.rs:87`), and all three
`AuditOps` impls (`store.rs`, `raft_store.rs`, `persistent_store.rs`) shard
identically, so every event in shard `Tenant(x)` carries tenant `x` by
construction. Post-filtering an already-sharded result would have passed
depth 1 and depth 2 and enforced nothing — exactly the failure mode the plan
flags for `shred_detection_latency_bound_ms`.

The predicates have real force at precisely one place: the **D5 peer
fan-out**, where `api_audit_query` merges JSON returned by other nodes'
`/admin/audit/query`. Those bytes are not this node's sharded store, so a
peer that is compromised, buggy, or mid-reconfiguration can widen the
caller's scope. Both kernels are wired there, in `peer_event_in_scope`.
`fragment_audit_table` is deliberately left unwired: it is local-only, so
the same check there really would be tautological.

**Lesson**: "wire predicate P at call site S" is not a reviewable
instruction until someone has checked whether S can observe a violation.
Half of this plan's remaining wiring items are stated that way.

### The real defect was authorization, and a second one was worse

`?tenant=<uuid>` returned any tenant's audit events to any admin-token
holder. Confirmed. But reading the fan-out turned up something sharper:
`fetch_peer_audit` **never checked the HTTP status** and sent **no
Authorization header**, while the peer endpoint sits behind
`admin_required`. So in any deployment with `KISEKI_ADMIN_TOKEN` set, every
peer answered 401; that body is valid JSON, has no `events` key, and fell
through `unwrap_or_default()` to `Ok(vec![])`. The peer was then counted as
*reachable* and the response still claimed `"aggregated": true` while
containing only local events.

An operator investigating an incident across nodes got a confident,
complete-looking, silently partial answer out of an audit log. That is a
worse property than the authorization hole it sat next to, and no test
caught it because **the BDD harness sets `KISEKI_ADMIN_AUTH_DISABLED=true`
(`cluster_harness.rs:628`) and docker-compose does the same**. The
permissive config masked it, exactly as running as uid 0 masked the ADR-049
tier-resolver defect on 2026-12-11.

**Lesson**: every test lane in this repo runs with admin auth disabled, so
no authenticated-path defect can be caught by any of them. This is a
standing blind spot, not a one-off. Candidate follow-up: one `@integration`
scenario that boots a cluster *with* a token set.

### 18d's estimate was wrong because its design was unbuildable

The plan said to "wire `can_access` as the approval gate the two audit
endpoints consult". There is nothing to consult: `ControlCommand` has seven
variants and none concerns access grants, no `AccessGrant`/`AccessRequest`
state exists in `kiseki-server` at all, and admin auth has no tenant-scoped
principal. Building it is 500–700 LOC against the tranche's ~140 LOC
estimate and is ADR-shaped.

Resolved (operator decision, 2026-12-12) as **secure default plus explicit
audited opt-in**: `KISEKI_AUDIT_CROSS_TENANT_READ`, default off, treated as
a documented downgrade per the ADR-038 §D4.2 precedent —
`SecurityDowngradeEnabled` at every boot while active, and each permitted
read recorded as an `AdminAction` in the read tenant's own shard. This
closes the default-open hole without removing `kiseki-admin audit query
--tenant`.

**`can_access` therefore still has no production caller.** That half of N5
is open and is not claimed as closed. The grant mechanism in control-plane
Raft (decisions 1 and 4) remains a future tranche; when it lands, the knob
becomes its coarse fallback rather than the only signal.

### N5 closed by renaming, not by privacy

`AccessRequest::is_active` hardcoded `access_grant_is_active`'s
tenant-isolation conjunct to `true`, making it a strictly weaker duplicate
of `can_access` under the name a caller would reach for first. The plan
asked for it to be made private; it is renamed `grant_window_open` instead.
Its callers are BDD steps in `kiseki-acceptance` that genuinely assert
window state, and privacy would have hidden it from the one crate that
legitimately wants it while leaving the misleading name for in-crate
callers — the wrong half of the problem.

Those steps are separately **bound to no scenario**: nothing in
`specs/features/` matches "cannot access tenant data until approved" or
"can read tenant config/logs". Giving them a home belongs to 18f.

### A harness hazard found on the way

`find_server_binary` (`cluster_harness.rs:940`) prefers
`target/release/kiseki-server` over `target/debug`. A developer who builds
debug and runs the BDD suite silently tests a **stale release binary** — my
first run of the new scenario passed a 200 against server code from before
the guard existed. Same class as everything else in this plan: the test ran,
the thing under test did not. Worth a `--locked`-style guard or a staleness
warning in the harness.

### Results

| Item | Before | After |
|---|---|---|
| Kernel fns referenced from production | 116/145 | **118/145** |
| Orphaned | 29 | **27** |
| `kernel-coverage-allow.txt` entries | 29 | **27** |
| `kiseki-server` + `kiseki-control` + `kiseki-audit` unit tests | 523 | **558** (all pass) |
| `control-plane.feature` scenarios | 8 | **9** (all pass) |
| Receipt regenerations | — | **0** (`*_kernel.rs` diff clean) |

Closed: N6, the fan-out integrity defect, the cross-tenant read hole, and
N5's naming half. Open: N5's enforcement half (`can_access` has no caller),
and the grant mechanism it needs.

---

## A structural constraint the plan did not account for (2026-12-12)

**An Anneal in-place unit compiles its target as a standalone crate: one
`crate_root`, the files `source_files` lists, and no external crates
linked.** A verified file therefore cannot reference another crate at all.

This invalidates a move the plan prescribes repeatedly. "Replace the body
with the kernel call" is *unperformable* inside a verified file — the
`kiseki_common::` path does not resolve (E0433) even though `cargo build`
succeeds, and editing the file at all invalidates the receipt's recorded
source digest. Commit 63a462f did exactly this for I-SF7 and turned
verify-lean red (23/24) in a way no local gate caught.

**The correct form of every such item is: put the kernel call at the
caller, and leave the verified file byte-identical.** That is also better
enforcement — a depth-1 live call site instead of a wrapper — so this is a
sharpening of the plan, not a concession. Phase 18h's
`effective_inline_threshold_under_mbps` item should be read this way, and
so should any other item whose target happens to sit in a verified file.

### The freeze rule's glob is too narrow

The standing rule says "no byte of any `crates/*/src/*_kernel.rs` changes
outside Phase 19". **Three of the 24 unit targets are not `*_kernel.rs`
files**, so nothing warns a developer who edits them:

| Unit | Target (not a `*_kernel.rs` file) |
|---|---|
| `inplace_format_versioning` | `crates/kiseki-common/src/versioning.rs` |
| `inplace_pool_capacity_thresholds` | `crates/kiseki-chunk/src/device.rs` |
| `inplace_shard_inline_threshold` | `crates/kiseki-log/src/shard_inline_threshold.rs` |

`device.rs` is an ordinary-looking device module and **Phase 20a (ADR-050
device lifecycle) will land in it**. Budget a receipt regeneration for
`inplace_pool_capacity_thresholds` in 20a, or keep 20a's new logic in a
sibling module and call it from there. The same applies to any 20b work
that reaches `versioning.rs` — which a persistence-format change
plausibly does.

The pre-commit check the plan proposes
(`git diff --quiet -- 'crates/*/src/*_kernel.rs'`) inherits the same blind
spot. It is superseded by `make unit-source-integrity`, which compares
digests against the receipts directly and so cannot miss a target
regardless of its filename.

### The gate that now covers this

`verification/unit-source-integrity.py`, in `make check`/`verify` and as
its own fast CI job. Per unit: does the target still compile the way
Anneal compiles it, and does its source still hash to what the receipt
attests. No Lean toolchain, no cargo-anneal, seconds not minutes. It
replays no proof — it only answers whether the code under the proof is
still the code the proof was taken against.

---

## Phase 18e — shard topology and log (2026-12-12)

### N1 / I-L15 confirmed, and worse than stated

The plan's finding was exact: `append_delta`'s docstring says it
*"Pre-checks maintenance mode and key range"* and the body checks only
maintenance. Reading further made it worse — **no append entry point on the
Raft path checked the range, and neither did the apply side.** The state
machine stores `range_start` / `range_end` from `LogCommand::UpdateShardRange`
(`state_machine.rs:1133-4`) and **never reads them**: Raft-replicated fields
that exist as dead state.

So an out-of-range delta was *committed through consensus and replicated*,
while the single-node `MemShardStore` rejected the identical request
(`store.rs:333`). Two implementations of one operation, disagreeing. The
window that matters is post-split: `split_shard` narrows the source's range
and hands the upper half to the new shard (`raft_shard_store.rs:2125`,
`:2165`), so a client writing through a stale topology map lands on the
wrong half. Demonstrated: with the guard removed the out-of-range append
returns `SequenceNumber(1)` — committed.

Fixed in one `precheck_append` shared by all **six** append entry points
(`append_delta`, `_with_forwarding`, `_raw`, `append_chunk_and_delta`,
`_with_forwarding`, and `append_intents`, which checks every item so one bad
key rejects the batch rather than committing a partially-valid group). Each
previously carried its own copy of the maintenance preamble; a comment asked
that they stay inline to keep them diff-comparable during the ADR-042 §4
review, which has landed. Six copies of a correctness check is how the drift
above happened.

### The verified kernel could not be used — a new failure shape

`key_in_shard_range_u64` takes `u64` prefixes. Production keys and ranges
are `[u8; 32]`, and `compute_shard_ranges` fills all 32 bytes (the first
3-shard boundary is `0x55` ×32). A key sharing a boundary's leading 8 bytes
but lower beyond them is inside the lower shard by the routing comparison
and *rejected* by a prefix comparison. **Wiring the verified predicate would
have made shards refuse writes the router had just assigned to them.**

So the rule ships as `kiseki_common::shard_range::key_in_shard_range_bytes32`
at full width, the kernel stays allowlisted with the reason inline, and
`specs/escalations/2026-12-12-il15-range-kernel-domain-mismatch.md` asks for
a 256-bit predicate to be appended in Phase 19.

**This is a third category the plan does not have.** Its taxonomy is
"orphaned" (nothing calls it) and "depth-2" (only a wrapper calls it). This
is neither: the kernel has no *reachable domain* — nothing in production
carries `u64` keys, so no honest caller exists at any depth. Phase 22b's
proposed boundary-witness check would not catch it; a **domain** check
would, comparing each predicate's argument widths against the production
types it is claimed to govern. Worth adding there, because the same question
applies to every `u64` predicate in the suite.

Note also what this does to the plan's cheap-items list: `key_in_shard_range_u64`
was named one of the five "genuinely cheap, just wire it" orphans. Of those
five, two have now turned out to be mis-specified rather than cheap — this
one and `effective_inline_threshold_under_mbps`, which could not be called
from inside its own verified file.

### Crate layering

The predicate sits in `kiseki-common`, not `kiseki-control`, because
`kiseki-log` carries `kiseki-control` as a **dev-dependency only** — the log
layer sits below the control plane. `arch-check` guards only the reverse
direction (control must not depend on data-path crates), so nothing would
have failed had the inversion been added; it was caught by the compiler and
then by reading the manifest. A second arch-check rule for this direction
would be cheap.

`route_to_shard` keeps its positional "last shard" test (it holds the map);
the replica form uses the value test (`range_end == [0xFF; 32]`, which
`compute_shard_ranges` guarantees). Two forms, one rule, so they are pinned
together by `scenario_router_and_replica_range_check_agree_on_every_boundary`
— 8 shard counts × every shard × 3 boundary probes, asserting both that the
checks agree and that the router sends each in-range key to the shard whose
own check accepts it.

### Still open in 18e

`is_cross_shard_exdev`, `next_placement_backoff_secs` and N3
(`select_min_leader_node` dead wrapper / `auto_split.rs` hardcoded
`NodeId(1)`) are not addressed here. N1 was separated out because it is a
replicated-write correctness bug rather than a wiring gap.

---

## Phase 18f outcome — BDD honesty, part (a)

Landed 2026-12-12 on `parity/phase-18f-bdd-honesty`. Test-only; zero
production lines changed, zero receipt regenerations.

The tranche was specified as "rewrite three steps that assert on state they
wrote themselves". All three were confirmed, three more of the same class
were found alongside them, and the sweep that found those turned up a
structural problem in the suite an order of magnitude larger than the
tranche. That last item is recorded as a new phase, not absorbed here.

### The named defect, confirmed and wider

Six `Then` steps across four ADR-035 drain scenarios performed the drain
inside the assertion: each called `DrainOrchestrator::record_voter_replaced`
in a loop and then asserted the state that loop had just written. Nothing
the orchestrator does sat between the action and the check.

Demonstrated rather than asserted: with `drive_voter_replacements` neutered
to drive zero replacements, every one of these scenarios passed before the
change and fails after it.

| Step | Scenario | What it did |
|---|---|---|
| `then_drain_completes_standard` | I-N4 mitigation | drove the replacements, asserted `Evicted` |
| `then_drain_bounded_time` | I-SF4 cap | drove them with a fabricated `NodeId(0xDEAD_BEEF)` replacement |
| `then_drain_completes_successfully` | Degraded replacement | drove them, inside `if let Some(draining)` |
| `then_each_shard_learner_added` | I-N3/I-N5 | empty body holding a comment |
| `then_rf3_preserved` | I-N3/I-N5 | empty body citing a non-existent test |
| `then_voter_target_node` | I-N4 mitigation | empty body citing a non-existent test |

### `record_voter_replaced` is bookkeeping, so two scenarios asserted nothing

The I-N3/I-N5 scenario claims *"a learner is added on a surviving node and
caught up"* and *"RF=3 is preserved at every intermediate state — no shard
observes RF<3 during the drain"*. Its `When` called `record_voter_replaced`,
which touches no membership at all — so **`add_learner` was never called
anywhere in the scenario**, and both steps were empty bodies. The scenario
named the single most important safety property of the drain protocol and
checked nothing.

It now fails if a voter is replaced before its learner joins.

### Three fabricated depth witnesses

`then_concurrency_bound`, `then_rf3_preserved` and `then_voter_target_node`
each named a `node_lifecycle::tests::*` unit test as the witness
discharging their depth obligation:

- `node_lifecycle::tests::concurrency_bound_respected`
- `node_lifecycle::tests::voter_replacement_preserves_rf`
- `node_lifecycle::tests::voter_replacement_prefers_active`

**None of the three exists, or ever has.** This is worse than an empty
assertion: the depth ladder in `.claude/roles/auditor.md` treats a named
unit test as discharging the obligation, so an auditor reading the step
would have marked it satisfied. A sweep of every `*::tests::*` citation in
the acceptance crate found exactly one that resolves
(`nfs_security::tests::warn_banner_text_is_pinned`), so the class was 3 of 4.

**Gate suggestion for 22b**: a citation of the form `mod::tests::name` in a
step comment should have to resolve to a real `fn name`. Six lines of
Python, and it closes the class.

### The honest version failed, so the test was changed to pass

`then_drain_bounded_time`'s own comment recorded why it fabricated its
outcome:

> Prior version asserted termination without driving any work, which failed
> deterministically on a fresh snapshot — this scenario was the persistent
> flake on `main` until this fix.

The assertion was made to pass by having the assertion do the work. The
fabricated replacement was `NodeId(0xDEAD_BEEF)`, a node in no registry, so
the orchestrator was recording voter slots as transferred to a node that
does not exist. This is the clearest instance in the repo of a red test
being resolved by weakening the test, and it is worth keeping as the
cautionary example.

### What the steps assert now

A recording `RaftMembershipAdapter` in the acceptance crate
(`tests/world/drain_adapter.rs`). `kiseki-control` has one, but it is a
private `#[cfg(test)]` fixture in `node_lifecycle.rs`, so the acceptance
crate cannot reach it — and a local one can additionally *record* every
call, which is what lets a `Then` assert on what the orchestrator asked
Raft to do rather than on orchestrator state.

Its `replace_voter` really mutates the voter set (promote-then-remove, so
the count never dips). An adapter that recorded calls without mutating
would let a broken orchestrator still present a drained membership — the
same shape of defect one level down.

The drives moved into the `When`s, calling `execute_drain` where the
scenario starts from `Active`, and `drive_voter_replacements` where the
`Given` has pre-staged `Draining` (`execute_drain` would fail the
Draining → Draining transition). Assertions are now: learner-adds per slot,
learner-before-replacement ordering, the target absent from the voter set,
and the adapter's call count cross-checked against the orchestrator's own
audit trail — two independent records that have to agree.

### `@deferred-feature` for the I-SF4 cap

"Drain concurrency bounded by I-SF4 cap" is now tagged. Its cap is
`migration_within_concurrency_cap`, a verified kernel with no production
caller, and `drive_voter_replacements` has no concurrency notion: it drives
one slot at a time, so "in flight" is never more than one and the bound was
satisfied **vacuously rather than enforced**. There is also no queue, so
*"remaining replacements are queued"* had nothing to observe.

The scenario stays as the contract pin and goes green when ADR-054 lands
(21c). The runner's deferral inventory in `tests/acceptance.rs` names it and
the blocking phase, per the convention already documented there.

### `operational.feature` — the unasserted half of a claim

The scenario says the re-issued drain *"is accepted and proceeds per the
standard protocol"*. `then_operator_reruns` called `request_drain` only, and
the matching `Then` asserted `state == Draining` — that is, it confirmed the
drain had **not** proceeded, while the scenario text said it had. The two
action steps were also annotated `#[then]`, with a comment explaining that
cucumber inherits the `And` keyword from the preceding `Then` line; they are
`When`s in the feature file now and annotated to match.

### The I-T1 access-grant scenarios had no scenario

Sixteen step definitions covering the entire `AccessRequest` lifecycle —
submit, queue, approve, deny, expiry, audit — were bound to **no scenario at
all**, so `can_access`, `access_grant_is_active` and the N5/N6 chain were
never exercised by the suite. Three scenarios now home them in
`control-plane.feature`.

Two defects in those steps beyond being unbound:

1. `then_can_read` is named *"can read tenant config/logs for `<ns>`
   namespace only"*. It asserted `grant_window_open()` — which 18d
   documented as explicitly **not** an authorization decision — and ignored
   its `namespace` argument entirely, so the word "only" was unasserted. It
   now asserts `can_access(own_tenant)`, the scope target, **and**
   `!can_access("org-unrelated")`. That last one is the discriminator:
   neutering `can_access` to hardcode `same_tenant = true` — which is
   precisely the N5 defect `is_active` shipped with — fails this scenario
   and nothing else.
2. Three audit steps did `audit_events.push("audit-event")`: the step wrote
   the record it existed to verify. `AccessRequest` has no audit hook on
   `new`/`approve`/`deny` and no `AuditEventKind` covers access grants, so
   there was nothing to assert. They now fail loudly naming the gap.

### Advisory: policy decided in the test

`when_prefetch_hint_tuples` and `when_declare_burst` implemented I-WA16 and
I-WA17 **in the test**, with the limits hardcoded (`tuples > 4096`,
`count > 10`) and the verdict written straight into the world. Neither was
bound to a scenario, so neither ran — but any scenario written against them
would have gone green with `PrefetchBudget::cap` still silently truncating
in production.

Kept rather than deleted, so the intended scenario stays on record, and made
to fail loudly so they cannot pass vacuously. 18c replaces them.

---

## New finding: over half the BDD step definitions are unreachable

Found while homing the IAM steps, by asking the general form of the
question. The number is large enough to be its own phase.

| Measure | Count |
|---|---|
| step definitions in `tests/steps/*.rs` | **3 531** |
| Gherkin step lines in `specs/features/*.feature` (raw) | **2 114** |
| distinct step lines, `Scenario Outline`s expanded | 1 971 |
| step definitions no scenario can reach | **1 867** |

**The floor is arithmetic and independent of any matcher.** Cucumber
requires a unique match per step, so at most 2 114 definitions can ever be
bound, and **at least 1 417 of the 3 531 are unreachable** whatever the
matching logic. Measured generously — plain strings matched exactly, regexes
by search, outline placeholders substituted with every `Examples` cell in
the file — the figure is 1 867, i.e. **53%**.

Spot-checked against the feature files directly: `the workflow is declared`,
`the response body is empty`, `a tenant admin role is provisioned`,
`TCP is available as fallback`, `the metrics reflect the last 60-second
window` — zero references each. Every step module is registered in
`steps/mod.rs`, so this is not a build artifact.

### Why it belongs in this plan

It is the reverse of the defect `fail_on_skipped` was added to catch. That
flag closed the forward direction — a scenario whose steps are undefined can
no longer be reported "skipped" and pass. The reverse direction was never
closed, and it is where fabrications wait: both advisory steps above, and
all sixteen IAM steps, were in this set. An unreachable step runs never, so
whatever it asserts or fabricates is invisible until someone binds it — at
which point it passes having tested nothing.

It also inflates every apparent-coverage number computed from step counts.

### What landed now

`verification/unbound-steps.py` + `verification/unbound-steps-ceiling.txt`,
wired into `make check` and a new `BDD Steps Are Reachable From A Scenario`
CI job. A **ratcheting ceiling, not a hard zero**: fails when the count
rises (a new step bound to nothing) and also when it falls without the
ceiling being lowered in the same commit, so reductions are recorded rather
than silently absorbed. Verified in both directions.

Reducing 1 867 is not funded by 18f. The gate exists so the number cannot
grow while that work is sequenced — which is the same posture 18a took
toward `kernel-coverage.py`: fix the measurement first, then remediate.

### Open question for the auditor

1 867 unreachable definitions is either dead weight to delete or scenarios
never written. Those are very different pieces of work and the split is
unknown. Sampling ~40 of them the way 22c samples enforcement-map rows would
size it; until then the ceiling holds the line.

---

## Phase 18e remainder outcome — and a High-severity defect found en route

Landed 2026-12-12 on `parity/phase-18e-remainder`. One of three items
wired, two blocked on a single absent subsystem, and a data-availability
bug found and fixed in the live split path.

### The defect: both split paths computed the midpoint wrongly

Found by asking the question this plan exists to ask — does the live path
use the verified rule? It did not, and its own version was incorrect.

`storage_admin.rs` (`SplitShard` RPC) and `store.rs` (`split_shard`) both
halved the 256-bit key range **per byte**
(`range_start[i] / 2 + range_end[i] / 2`), dropping the carry between
bytes. Verified against the real `range_point` algorithm: at **3
successive lower-half splits from the default 64-shard topology** the
computed midpoint lands exactly on `range_start`, while the range is still
2^248 wide and the true midpoint is 2^247 away. Neither path checked that
the midpoint was interior, so the source shard was left an empty range,
every delta moved to the new shard, and — with 18e's I-L15 pre-check now
live — the source shard refuses every write routed to it. Above ~129
shards the midpoint can land *below* `range_start`, inverting the source
range and overlapping the preceding shard.

Both sites now use `auto_split::compute_midpoint`, plus a new
`LogError::ShardRangeIndivisible` → `FAILED_PRECONDITION`. Two regression
tests; the first failed before the fix with `source shard left with an
empty range [[0,0,0,0], [0,0,0,0])`.

**This is the clearest evidence so far for the plan's premise.**
`compute_midpoint` was correct, unit-tested, and had zero production
callers, while the shipped path carried a wrong hand-rolled copy of the
same rule. A proven-but-unwired rule is not inert — it leaves the live
path free to diverge, and nothing compares the two. Every previous finding
in this programme was a rule *not applied*; this is the first where the
unwired rule's absence actively admitted a defect.

Full detail, including the operator question about already-split
topologies, in
`specs/escalations/2026-12-12-split-midpoint-carry-loss-and-absent-placement-subsystem.md`.

### Item 1 — `is_cross_shard_exdev`: wired

Both arms of `CompositionStore::rename` (volatile overlay and durable row)
compared `shard_id != target_shard` inline, so the I-L8 rule lived in two
places and the kernel had no caller. One helper now, so a third rename
path cannot drift.

Three tests, two of which exist specifically to discriminate the *wiring*
rather than the rule: the kernel takes the two shard UUIDs as four `u64`s,
so shard ids differing in only the high half catch a wiring that passed
one half, and the same-shard case catches a hi/lo swap. Both sabotages
were confirmed to red exactly those tests.

Orphan count 27 → 26.

### Items 2 and 3 — blocked, and blocked for the same reason

The plan lists `next_placement_backoff_secs` and N3
(`select_min_leader_node`) as independent wiring items. They are two faces
of one absence: **there is no automatic split or placement subsystem in
production.**

| Module | Production call sites |
|---|---|
| `auto_split.rs` (`check_split`, `plan_split`, `compute_midpoint`, `execute_split`) | **0** |
| `split.rs` (`compute_split_plan`, `check_and_plan`) | **0** |

`compute_midpoint` now has one, from the fix above. The trigger machinery
still has none. `enforcement-map.md:124` already records "I-L6/I-L11 have
no background evaluators" and marks I-L12 UNBUILT at `:103`/`:146` — but
`specs/invariants.md:27` still marks **I-L6 "Confirmed"**, which is the
Specified/Proven/Enforced conflation the enforcement-map has separated and
`invariants.md` has not.

N3 is additionally blocked by layering: `select_min_leader_node` is in
`kiseki-control`, `auto_split.rs` is in `kiseki-log`, which carries control
as a dev-dependency only — so wiring it would invert the direction the
`arch-check` rule added in 18e now forbids. **That rule earned its place
within one tranche of being written.**

### The scenario that covered I-L12 fabricated both halves

ADV-033-8's `When` pushed the string `"AutoSplitFired:s5"`; no split
occurred. Its `Then` for *"leader is placed on a node in {Active,
Degraded} — NOT on node-1"* did
`world.raft.shard_leaders.insert(name, "node-2".into())` — it **assigned
the placement it existed to verify**. Now `@deferred-feature` with both
steps failing loudly.

### Running total: the plan's own hit rate

Seven of fifteen attempted items across 18d/18e/18f/18e-remainder proved
mis-specified — a domain mismatch, a structural impossibility, two
estimate misses, and now three items blocked on absent subsystems rather
than being wiring at all. Of the five the plan called "genuinely cheap,
just wire it", **three** turned out not to be. The Phase 20 person-day
figures should be read with that margin.

### A pre-existing catalogue of the 18f defect class

`specs/fidelity/INDEX.md:258-270` already describes the exact defect 18f
fixed — `Then` steps that call `world.audit_log.append(AuditEvent{…})`
themselves — with a prescribed fix (capture the tip before the `When`,
assert it advanced as a side-effect) and a count: **6 in `chunk.rs`, 5 in
`auth.rs`, plus uncounted sites in `operational.rs` and `admin.rs:331`**.
It was never carried out.

The three IAM audit steps fixed in 18f are instances, and the action item's
clause (c) — "where the production code does not emit, file an escalation
so the implementer either wires emission or marks the spec invariant as
DOCUMENTED only" — is what those three now do.

This is a better-sized follow-up than the open 1 867-unreachable-step
question: it is a named list of ~11+ sites with an agreed fix. Recommend it
as the next BDD-honesty tranche.

---

## Phase 18 decisions, 2026-12-13

Four decisions taken after the tranche items were grounded against code.
The groundings matter as much as the answers, because three of the four
items were described incorrectly in the plan.

### 18c — `WorkloadPolicy` is derived from `Namespace` config

`WorkloadPolicy` (`kiseki-advisory/src/policy.rs:390`) has **no production
construction path** — `new` is called only from
`tests/workflow_advisory_unit.rs:270,:716`. Since every 18c item reads
policy, the tranche had no runtime source for the thing it gates on.

**Decided**: build it from the per-namespace config the control plane
already stores and serves. No new RPC and no new proto surface; the cost
is coupling the advisory service to the `Namespace` shape, which is
acceptable against the alternatives (a dedicated fetch RPC with its own
staleness semantics, or a cluster-wide static policy that would defeat
`k_anonymity_minimum` and per-tenant priority caps outright).

This unblocks `k_anonymity_minimum` as genuinely per-tenant.

### 18g — the server becomes the stream-cap enforcement point

Grounding, which inverts how the plan reads: **the native server does not
enforce per-tenant stream caps at all.** `ServerImpl.stream_caps` and
`ServerImpl.max_streams_per_tenant` (`native/server.rs:69-71`) are
`#[allow(dead_code)]`, `max_streams_per_tenant` is read **nowhere**, and
the comment at `:66-67` says the fields exist so "runtime wiring in Phase
4 doesn't churn the public `ServerImpl` shape."

The only live guard is **client-side and cooperative**
(`kiseki-client/src/native/stream_slot.rs`, whose own module doc says "the
client cooperates"). A well-behaved client limits itself; a buggy or
hostile one is unbounded. I-NG11 is therefore not enforced against
untrusted clients today.

**Decided**: `ServerImpl::admit_stream` calls the kernel before staging
allocation on all five streaming handlers; the client-side slot guard stays
as an early-reject optimisation.

### 18g — `cap == 0` means reject-all, matching the frozen spec

Client production code treats `cap == 0` as "no cap"
(`stream_slot.rs:52`: `if self.cap_per_tenant > 0 && current >= …`). The
verified kernel is `active_tenant_streams < max_streams_per_tenant`
(`kiseki-proto/src/native_gateway_kernel.rs:49`), so `max = 0` rejects
every stream, and `SatisfiesING11StreamCap` is a complete iff — the proof
*requires* that reading.

**Decided**: flip the client to match the kernel. Spec-correct, and it
keeps the proof meaningful without touching frozen Lean.

**This is a breaking change** for any deployment that set `0` expecting
unlimited: it silently becomes reject-all. Needs a release note, and the
BDD scenario "cap of 0 rejects every stream" that Phase 19e records as an
unwitnessed boundary.

### 18h — `should_refuse_skew_writes` is removed from the tranche

**Not** decided as delete-or-construct, because the premise was wrong.
Investigating "why isn't it wired up?" found that the input does not
exist: nothing measures clock quality (every site hardcodes
`ClockQuality::Ntp`), nothing constructs a `SkewObservation`, and the chaos
injector the plan says gives the BDD lever "for free" is write-only.
Wiring the refusal today would produce a gate that is reachable, covered,
and refuses nothing — ever.

I-T6 is marked `Confirmed` and none of its three clauses is implemented,
while the write-refusal behaviour the code implements is in no invariant at
all.

Escalated to
`specs/escalations/2026-12-13-i-t6-clock-quality-is-asserted-never-measured.md`.
18h's two claims about this item are false and should be struck.

**No new ADR.** I first wrote that the measurement layer needed one; it
does not, and checking cost two greps. **ADR-035:87** already specifies
*"Node self-reports clock quality `Unsync` (I-T6)"* with
`DegradationKind::ClockUnsync` at `:144`, and **ADR-047:94** already
specifies the refusal — *"a node beyond B (NTP failure) is fenced from
ingress"* — with `:61` listing wrong-LWW-winner as the tracked risk and
`:48` making O1's correctness depend on that bound. `ClockSkewDetector`'s
`soft_limit`/`hard_limit` are an implementation of ADR-047's `B` that was
never connected to it.

So this becomes a **completion tranche** like 21d (ADR-034), not a new-ADR
tranche like 21a/21b. The rule it follows: before proposing an ADR for
behaviour found unspecified in `specs/invariants.md`, grep the ADR set —
the invariant index and the ADR set are not the same corpus, and a gap in
one is not a gap in the other.
### Crypto-shred: a force-override is recorded only when a hold was actually overridden (2026-12-13)

Today `api_keys_shred` (`admin_extra.rs:3152`) emits
`crypto_shred_force_override_event` **unconditionally on every request**,
and `check_shred_allowed` (`kiseki-crypto/src/shred.rs:56`) — the function
that evaluates retention holds — has **zero references anywhere**. So
every shred is recorded as a force-override and no hold is ever checked,
which means the audit log cannot distinguish a shred that legitimately had
no holds from one that bypassed a retention hold. ADR-010 §4 makes
override the exception, requiring `force_without_hold_check: true` plus a
documented reason.

**Decided**: `api_keys_shred` calls `check_shred_allowed` and **refuses**
when a hold exists unless the request carries an explicit override. The
force-override event is emitted **only when an override actually
occurred**; an ordinary shred with no holds gets an ordinary
`KeyDestruction`. ADR-010 §4 is not amended — it was right.

Consequences: `KeysShredBody` gains the override flag and reason;
`check_shred_allowed` gains its first production caller; the shred path
needs the hold input, which is ADR-051's `RetentionOracle` — so this is
**sequenced behind 20b**, not available now. Until it lands, the audit
trail over-reports overrides, which is the safe direction (it claims less
authority than it has, rather than more).

### Tenant-selectable KMS is in scope (2026-12-13)

Four `TenantKmsProvider` implementations exist and are feature-gated in
`release.yml:170` (`kms-vault`, `kms-aws`, `kms-azure`, `kms-gcp`), but
the only registry holding them is
`crates/kiseki-acceptance/tests/world/kms.rs:11` — **test-only** — and
`kiseki-server` contains no reference to `vault` at all. A tenant cannot
select a KMS provider through the product.

**Decided**: needed, not descoped. ADR-028's external-KMS story gets a
configuration surface: a production provider registry, a per-tenant
provider selection persisted in control-plane state, and the
`PolicyChange` audit event ADR-057 §1 claim 4 describes.

This also unblocks the honest form of the crypto-shred decision above —
`api_keys_shred`'s message ("tenant-side KMS destruction is the
authoritative step") is only true for a tenant who *could* configure a
tenant-side KMS.

**Not yet sized or sequenced.** It is a new configuration + persistence
path across `kiseki-server`, `kiseki-control` and proto, so it is nearer
21b than an 18x tranche. Per the ADR-precedence rule it needs **no new
ADR** — ADR-028 owns external tenant KMS providers; this is an amendment
to it if anything needs recording.

## 22c Log family: 11 rows audited, 5 findings, and their epistemic status (2026-12-13)

First 22c tranche, run as three delegated read-only audits against
`.claude/roles/delegate.md`. 11 of the family's 15 rows carried `—`; all 11
now have a verdict. I-L6, I-L11, I-L12, I-L13 already had one.

**Read the status column before acting on any row below.** Every finding here
is recorded with how it was established, because the failure mode this
programme exists to prevent is exactly a reasoned claim hardening into a
remembered fact. Grep-confirmed code *shape* is not a manifested bug.

### Verdicts

| Row | Verdict | Note |
|---|---|---|
| I-L1 (total order within shard) | PARTIAL | enforced on both durable paths; one reachable breach on the mem path |
| I-L2 (durable on majority before ack) | PARTIAL | POSIX path waits on Raft commit; S3/native ack on the intent quorum instead |
| I-L3 (delta immutable once committed) | **ENFORCED** | by structural absence of any mutation path. Row's "Append-only SSTable format" is wrong — fjall LSM + postcard snapshot |
| I-L4 (GC requires all consumers advanced) | PARTIAL | 3 of its 4 claims hold; claim 3 does not |
| I-L5 (composition visible only after chunks durable) | PARTIAL / arguably DIVERGENT | holds on POSIX + multipart; not on the default S3/native single-shot path |
| I-L7 (header/payload structural separation) | PARTIAL | structure enforced; "tenant-encrypted payload" divergent |
| I-L8 (cross-shard rename = EXDEV) | PARTIAL | kernel wired and correct; `CompositionOps::rename` has no production caller |
| I-L9 (inline payload immutable after write) | PARTIAL | true by absence of a rewrite path; nothing checks it |
| I-L10 (initial shard topology) | PARTIAL | formula enforced on one path; two-phase creation + rollback UNBUILT; "Replaces" claim false |
| I-L14 (merge preserves total order) | **UNBUILT** | shipped merge does no copy; ADR-034 protocol has zero production callers |
| I-L15 (persistent namespace shard map) | PARTIAL | durable as a projection of the control-plane Raft log, conditional on `data_dir` |

### The five findings, with what established each

| # | Finding | Status | Settled by |
|---|---|---|---|
| 1 | `MemShardStore::split_shard` re-issues a live sequence: moved deltas keep `header.sequence` (`store.rs:257-264`) but the new shard's `tip` is set to the moved *count* (`:282`), and `next_seq = tip + 1` (`:371`). Reachable via `storage_admin.rs:1351`. | **INFERRED — arithmetic read off the source, never executed** | a ~20-line unit test in `store.rs` |
| 2 | `persistent_store.rs:240` does `let _ = self.store.append(seq.0, &persisted);` then `Ok(seq)`. On that path `min_acks` is 1, so the discarded write *is* the quorum. | `let _` CONFIRMED by read; that it acks a *failure* is INFERRED | unit test with a failing backing store |
| 3 | `InstrumentedLogOps` (the default wrapper — observability defaults on) does not override `earliest_visible_seq`; 0 occurrences in `instrumented.rs`, trait default returns `0` (`traits.rs:264`). The hydrator's ADR-040 compaction-gap detection reads that value (`hydrator.rs:377`). | absence CONFIRMED; "detection can never fire" is INFERRED | unit test on the wrapper |
| 4 | I-L5: chunk fan and intent fan run concurrently (`mem_gateway.rs:3529` `tokio::try_join!`); the committer incorporates every pending intent with no chunk-durability predicate; **no intent retraction exists anywhere** (0 grep hits). `intent_committer.rs:240` and `shard_committer.rs:142` cite data-before-metadata ordering *as their I-L5 proof* — the producer stopped honouring it when the fans were parallelized (`e1d9508`). | structure CONFIRMED; **nothing observed — no cluster run** | `@integration` BDD on a real 3-node cluster. Most likely of the five to be a false alarm |
| 5 | I-L7: delta payloads are not encrypted. Every production construction leaves AEAD metadata empty (`state_machine.rs:688` and `:267`, `raft_store.rs:508,601,664`); the hydrator never decrypts and writes the file name as cleartext; `kiseki-log` has **no `kiseki-crypto` dependency at all**. | ESTABLISHED by reading; no execution needed | nothing — it is a spec/code divergence, not a bug. Needs a decision, not a fix |

### Sequencing

- **Tier A — settle by unit test.** Findings 1, 2, 3. All three live in
  `kiseki-log`, so **one agent serially**, not three in parallel: three would
  contend on the same crate's files and the cargo lock. Failing test first per
  the bugfix protocol; a test that passes on unmodified code kills the finding,
  which is a result, not a waste.
- **Tier B — finding 4, diagnose only.** The fix is a design decision
  (serialize the fans / add a chunk-durability predicate to the committer / add
  retraction) and **ADR-047 owns the decoupled ack**, so this escalates rather
  than spawning a competing ADR.
- **Tier C — documentation.** These 11 verdicts into `enforcement-map.md`,
  I-L3's "SSTable" wording, and finding 5 as an escalation.

**Lean is the wrong tool for 1–3** and was considered: a kernel predicate
would cost a Phase 19 receipt regeneration and a proof to learn what a unit
test settles in two minutes. Lean is how these become unfalsifiable later, not
how we find out whether they are broken now.

### A premise of the brief that did not hold

The briefs warned that ~26 enforcement-map rows cite code that does not exist.
That did **not** apply to I-L1/L2/L3/L5: every named enforcement point exists
and is production-reachable, and three of the four turned out substantially
real. Recorded because a disconfirmed premise is worth as much as a finding —
`—` meant "never checked", not "not enforced".

### Layer precedence applied to these findings (2026-12-13)

Re-framed under the rule now recorded in `.claude/roles/architect.md`
("Layer precedence"): **specs are ground truth, ADRs are a view of them**, and
code / tests / docs / `verification/` are assumed out of sync until checked.
A finding is not complete until it names *which layer is wrong*. Two of the
five above were written as neutral divergences; both are code defects.

**Finding 4 (I-L5) — the code is in breach, and there is no ADR conflict.**
I-L5's own text (`invariants.md:26`, status **Confirmed**) says "Normal
writes: protocol enforces **chunk-before-delta ordering**", so the
requirement is in ground truth and not merely in the two committer comments.
ADR-047 does not authorize departing from it: `:19` names I-L5 "the existing
floor (group-commit allowed)" and `:13` gates the ack on "data AND metadata on
`min_acks`". ADR-047 defers *visibility in time* (async apply, bounded by
I-CS2 per I-NG2 / §F-3); it nowhere permits visibility *before chunk
durability*. The delegated audit reported "ADR-047's text never states the
ordering" — true of ADR-047, and the wrong place to look, because the spec
states it.

Consequence: no architect decision is needed on **whether** this is wrong, only
on **how** to fix it (serialize the fans / add a chunk-durability predicate to
the committer / add intent retraction). The ack is in fact correct -- it waits
on both fans via `try_join!`. The breach is **visibility**: the composition row
and name binding are created before either fan and are resolvable through the
volatile overlay, and on chunk-fan failure the durable intent survives with no
retraction path and is later incorporated. Still unobserved: needs the
`@integration` scenario.

**Finding 5 (I-L7) — the code is in breach.** The spec requires a
tenant-encrypted payload; production never populates the AEAD metadata and
`kiseki-log` has no `kiseki-crypto` dependency. Ground truth wins, so this is
a defect against a confidentiality invariant, not a difference of opinion. It
is not fixable as a drive-by: it needs the key seam ADR-055/21a owns.

**A spec-side correction, which is the rarer direction.** I-L2
(`invariants.md:23`) is still status **Proposed**, and its parenthetical
"(Impl note: current impl is the stricter synchronous form — Raft commit+apply
on the ack path; relaxing it to this floor is the open write-perf work.)" is
**stale** — the decoupled async form ships for S3/native
(`runtime.rs:870-873`: "ADR-047 decoupled-ack is THE write path for
async-eligible surfaces — no capability gate"). That note describes an
implementation that no longer exists, so here the *spec* is what needs
amending, deliberately, not the code.

## The `docs/decisions/adr/` mirror is 27 % divergent from `specs/architecture/adr/`

Found while landing the ADR-022 rev-6 amendment (per-shard Raft log
databases), measured rather than estimated:

```
identical at HEAD : 38
DIVERGENT         : 14
missing from docs : 0
```

Divergent: ADR-005, 008, 013, 014, **022**, 023, 024, 026, 029, 030, 032,
038, 040, 042.

ADR-022 was the worst case found: its mirror was still at **rev-1**, titled
"Storage Backend — redb (Pure Rust)", status `Accepted`, dated 2026-04-20 —
missing rev-2 (fjall on the composition path), rev-3 (fjall on the Raft log)
and rev-4 (fjall on chunk + fragment meta) in their entirety. A reader of the
`docs/` tree would conclude the system stores everything in redb. It does
not: real `redb::` use is down to three files — `kiseki-view`'s
`PersistentRedbStorage` (wired at `crates/kiseki-server/src/runtime.rs:2128`)
and `kiseki-server/src/tuning.rs`'s `tuning_params` table.

**Only ADR-022 was synced** — the file this tranche touched, brought from
rev-1 to rev-6 in one copy. The other 13 are left divergent deliberately
rather than fixed in passing: each needs a read to establish which side is
right, and under the layer-precedence rule
(`.claude/roles/architect.md`) specs are ground truth, so a blind copy would
be asserting that without having checked.

**Open question for the architect, not decided here:** a hand-maintained
mirror that is 27 % divergent is not being maintained. Either it is generated
from `specs/architecture/adr/` by a `make` target with a CI check that the
trees match, or the duplication should end. Recording the measurement so the
decision is taken on evidence.

Related: ADR-022 rev-5 (the `SmallObjectStore` fjall swap) is cited by
ADR-049 §5 and by `crates/kiseki-chunk/src/small_object_store.rs` but has no
section in ADR-022 in either tree. Noted, not closed.

## Tier 2 is not green on `main` — measured 2026-12-13, three runs

`CLAUDE.md:15` says "BDD acceptance: 321 scenarios. CI green: 320 pass +
1 `@flaky`". Both numbers are wrong. The suite runs **370 scenarios**, and
a clean `main` worktree at `62e1f71` fails two of them.

Three `make test-slow` runs, one of them a `git worktree` at `main` with
the shard-key change absent:

| Scenario | loaded (branch) | quiet (branch) | **main** |
|---|---|---|---|
| GH #99 — 2 of 6 shards never elect a leader (`multi-node-raft.feature:608`) | ✘ | ✘ | **✘** |
| Write latency within SLO (`:273`) | ✘ | pass | pass |
| Split boundary is the 256-bit midpoint (`:554`) | pass | ✘ | pass |
| Native client dial (`native-gateway.feature:20`) | ✘ | ✘ | pass |
| Writes resume after quorum restored (`:70`) | pass | pass | **✘** |

Two conclusions, and one thing deliberately left unresolved:

1. **GH #99 is deterministic and pre-existing** — 3/3 runs, including
   main. Its panic names the mechanism: the control-plane apply hook
   registers each shard's Raft group on every node, but the assigned
   leader never calls `initialize_membership`, so the groups sit as
   empty-membership learners that can never elect or accept a write.
   That is a real unbuilt path, not a flake.
2. **The rest of the suite is environment-flaky at ~2-3 failures per
   run**, with a rotating cast — main produced a failure neither branch
   run did. None of the five is tagged `@flaky`, so none gets the two
   retries `acceptance.rs:781`'s `retry_filter` grants.
3. **Not resolved:** the native-dial failure appeared in 2/2 branch runs
   and 0/1 main runs. That is too little evidence to attribute to the
   shard-key change and too much to dismiss. Settling it needs n≥3 per
   side, which was not run.

The first conclusion is the one that matters for this programme: a Tier 2
gate that is red on main cannot gate anything, and a `CLAUDE.md` line
claiming it is green is precisely the defect class these files exist to
prevent. The count was stale by 49 scenarios.

## 13 of 52 ADR mirrors disagree with ground truth (2026-12-13)

`specs/architecture/adr/` and `docs/decisions/adr/` are **hand-maintained
copies** — no Makefile target, no script syncs them. Measured today:

```
005 008 013 014 023 024 026 029 030 032 038 040 042
```

Found while amending ADR-029, whose `docs/` copy never received the
**2026-05-04 sync-cadence amendment** — 17 lines covering group commit,
`KISEKI_CHUNK_FLUSH_INTERVAL_MS`, and why `DirectAligned` under `O_DSYNC`
makes group commit a no-op. So the published mirror of a durability ADR is
missing the amendment that defines its durability window, and the two
copies' I/O-strategy tables have different columns.

**RESOLVED same day.** Two corrections to the paragraph above, both of
which I had wrong when I wrote it:

1. **"The mirror is the stale one" was false in one case, and it was the
   one that mattered.** ADR-008's accepted **Rev 2** (2026-05-15, per-shard
   leader exposure) existed ONLY in `docs/`; `specs/architecture/adr/008`
   was a 46-line stub. For that decision the mirror was authoritative and
   the source incomplete. Merged into `specs/` (46 -> 230 lines). A bulk
   `cp specs -> docs` done without checking would have destroyed it.
2. **"13 files is its own change" undersold how cheap it was.** Reading the
   other 12 took one pass: all are cases where `specs/` holds a later
   rewrite. One further detail was recovered rather than overwritten —
   `docs/038`'s rev-2 status line named the shipped modules and feature
   file where `specs/` said only "code fully shipped"; that is now a line
   in specs/038's revision history.

Fixed with `make docs-sync` (one-way, specs -> docs) plus
`verification/adr-mirror.py` in `make check`. Byte equality, **no
allowlist** — a per-file exemption is how 13 files drifted. Copy rather
than symlink because `book.toml` sets `src = "docs"` and CI runs `mdbook
build`; symlink traversal could not be verified locally (no mdbook here),
so it would have been an unverifiable change to a CI-gated path.

Two negative controls pass: a hand-edited mirror fails, and a published
ADR with no source fails with a warning to READ IT BEFORE DELETING —
the ADR-008 shape, encoded in the gate rather than left as a lesson.

Also stale in the paragraph above, now checked: the plan's "two ADR-049s,
`049-bdd-impact-survey.md` absent from the mirror (53 vs 54)" no longer
holds. Only `049-cluster-device-inventory-and-metadata-placement.md`
exists, and filename parity is exact at 52/52 — so the ADR-hygiene item
recorded as blocking Phase 20a is already closed.

## Two more gates that do not gate, and one doc/tracker contradiction (2026-12-13)

Found while auditing `docs/performance/*.md`. Both are the programme's own
thesis in places the plan does not look: **a gate that runs is not a gate
that gates**, and neither of these even runs.

### `make perf-gate` is not in CI, and its floor is below the measured state

- The target exists (`Makefile:201`) and `scripts/perf-gate.sh` implements
  what `docs/performance/perf-gate-baseline.toml` describes.
- `grep -rln 'perf-gate' .github/workflows/` → **zero matches**. It is a
  manual pre-merge convention, so nothing fails when it is skipped.
- The pin is stale **by the file's own rule** ("bump `pin` whenever a
  deliberate perf change lands"). `e00c9e5` is still an ancestor of `main`
  so the gate still builds, but two deliberate perf changes landed after
  it: `88d9d53` (#226, cut ingress per-op occupancy) and `ea0b070` (#269,
  epoch-partitioned intent store, +42 % sustained). 80 commits, six months.
- **Consequence:** the floor now sits below the measured state, so a
  regression that gives back #226's and #269's gains passes.
- Not fixed here. Bumping the pin honestly requires *running* the gate and
  recording the measured ratio in the bump commit — which needs a build and
  a local 3-node harness. Writing a new pin without that measurement is the
  exact defect this programme exists to remove.

### `hot-path-trace` is compiled by no CI lane

Recorded already in `specs/escalations/2026-08-27-write-path-to-half-read.md`;
repeated here because it is the same class. The `pif.*` sub-spans exist but
are behind a default-off cargo feature, so a stock release binary emits
nothing and no lane proves the macros still compile.

### `#128` — the docs and the tracker disagree

`docs/performance/README.md` and `roadmap.md` both assert #128 (NFSv3 mount
on a multi-node cluster) is fixed. `gh issue view 128` → **OPEN**, titled
"NFSv3 mount fails on multi-node cluster (showmount RPC 'Unable to
receive')". Marked unreconciled in all three places rather than guessed at;
resolving it needs a live multi-node NFSv3 mount, which is Tier 3 work.

### Also found: two incompatible `W`-series

`roadmap.md` runs W1–W7. The dated snapshot record runs a *different* W7
plus W8–W12 (W8 = roadmap's W1 renumbered; W11, W12 landed). **W8–W12
appear nowhere in `roadmap.md`** — three landed write-path levers absent
from the gap-and-plan document, and `W5` names two different items inside
one file. A ledger table now covers all of them in `roadmap.md`, with a
"do not add a W13" note. `W10` exists in neither series.

## Cluster scaling is blocked by an unimplemented invariant (2026-12-13)

Escalation filed:
[`specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md`](../escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md).

Measuring the write path for the perf programme turned up a parity defect of
the exact shape this programme exists to find, on the scaling axis rather
than the proof axis.

**I-N3 specifies RF=3 per shard and is marked "Spec-only (ADR-035)". The
code gives every shard the entire cluster as voters**
(`runtime.rs:865-866` → `raft_shard_store.rs:1137` →
`openraft_store.rs:316-325`), and no production code ever changes a voter
set — every `change_membership` / `add_learner` / `remove_voter` in the tree
is test-only.

Consequences, one measured and one structural:

- Under load the cluster runs at **0.28 cores and ~72 % off-CPU**; nothing
  is saturated. It is blocked, not busy.
- Aggregate write throughput is `B·N·D/RF`, which at `RF = N` collapses to
  the constant `B·D`. **Adding nodes cannot raise it** — each node brings
  one device of capacity and one more fsync per shard round, and the two
  cancel. At RF=3 the same expression is linear in N.

So one root cause blocks two specified behaviours: write scaling, and
ADR-035's drain replacement step (which requires a node *outside* a shard's
voter set — unsatisfiable when every node is in every set).

**It also reclassifies the perf work.** The unexplained ~424 ms of the
449 ms round is an efficiency defect, not the blocker: with RF=3 the
existing 64-shard fanout clears the audited 100 k floor at today's round
latency. The programme has been optimising per-shard latency while the
scaling axis was blocked. Priority stated in the escalation: RF=3 placement
over the 424 ms RCA, with a measurement (round latency vs node count vs
shard count) to precede either.

Not actioned here — this is a measurement and a filing, no code change.

## Programme sizing (migrated 2026-12-13, estimated 2026-12-12)

Migrated from the plan-mode scratch file before deleting it — this was the
only section of that file not already carried here. **An estimate from
2026-12-12, not a measurement**, and partly overtaken: the open-ADR set was
since recounted as 11 rather than 4 (see above), which this table predates.

| Phase | Size | Person-days |
|---|---|---|
| 18 | ~1 560 LOC + ~37 unit + ~10 BDD | ~34 (~9 calendar days at 4-5 implementers) |
| 19 | ~120 LOC Rust + ~490 LOC Lean + 5 regens | ~12, serialized, one person |
| 20a/20b/20c/20d | ~2 950 LOC + 68 unit + 16 BDD + 4 e2e | 75-95 |
| 21a/21b/21c/21d | ~2 470 LOC + 53 unit + 11 BDD + 2 e2e | 62-77 |
| 22a/22b/22c | ~120 LOC Python + docs + audit | 28 (+ unbounded remediation) |
| **Total** | **~7 900 LOC Rust + ~490 LOC Lean + ~175 unit + ~40 BDD + ~6 e2e** | **~230-280 = 11-14 engineer-months** |

With 4 implementers + 1 auditor: **5-7 calendar months**, excluding
remediation of the ~50 findings Phase 22c is expected to produce.

**The estimate is a floor**, for three structural reasons:

1. **20b is a persistence-format change in the hottest metadata path.** Its
   own ADR calls the attribution mechanism "the main implementation cost and
   the main design risk". The comparable change here — ADR-040 — took two
   revisions and an adversary review producing 3 Critical + 4 High findings.
2. **Phase 18 is labelled wiring, but half is feature-building.**
   `required_for_writes`, `k_anonymity_minimum`, `crypto_shred_policy`, the
   two `CacheL1` fields, the MiB/s meter, the skew monitor and a real
   `WorkloadPolicy` construction path do not exist. "Just wire it" is
   accurate for exactly five of the 30 orphans.
3. **The 47.5 % non-enforcement rate on sampled rows is a measurement.** If
   it holds across the other 117 rows, the work above is roughly *half* the
   programme — unknown until 22c runs.

### Why the plan file was deleted

`~/.claude/plans/rustling-hugging-rocket.md` (43 KB, 2026-12-12) was a
plan-mode scratch copy, superseded by this file (127 KB) and not referenced
from the repository. It had become actively misleading: it still named
**ADR-052 and ADR-053**, deleted in `ba75a31` ("delete ADR-052 and ADR-053;
amend ADR-009 and ADR-035 instead"), and the closed "two ADR-049s" item.
Reading from it produced two wrong ADR citations in one session before the
tree was checked. State lives in the repository, where the gates can see it.


## Phase 22d — the three promoted families now have proof, and the gate that was not reading it (2026-12-14)

Phase 22a promoted 26 ADR-only invariant IDs into `specs/invariants.md`,
taking the catalogue to **211 invariants / 22 families**. Three of the
resulting families arrived with no proof of any kind: `I-TQ` (ADR-045),
`I-SE` (ADR-048), `I-DI` (ADR-049). `16b62d09` reconciled the document
layer; `e120fab0` closes the proof gap.

### What landed

| Module | Family | Theorems |
|---|---|---|
| `protocols/TierQuotaAccounting.lean` | `I-TQ1`..`4` | 10 |
| `protocols/SlabCompactorTiering.lean` | `I-SE1`..`6` | 9 |
| `protocols/DeviceInventoryBudgets.lean` | `I-DI2`/`4`/`6`..`12` | 13 |

`verify.sh` now reports **9 modules / 37 theorems** (was 5 / 24). All 37
replay through `leanexport` + `nanoda_bin` with `0 sorryAx` and
constructive axioms only; full `make verify-lean` green including 24/24
Anneal units and a clean receipt audit.

### These are deliberately the weakest proofs in the tree

Modules 6-8 differ in kind from 1-5, and their headers plus
`verification/README.md` say so rather than leaving it to be discovered:
their owning ADRs are **all `Proposed`**, and **no Anneal MIR unit binds
them to production Rust**. They are Specified-and-Proven. They are not
Enforced, and nothing in this phase moved them toward Enforced.

`DeviceInventoryBudgets` also records the limit that matters most:
**`I-DI10` exists precisely because Float64 addition is non-associative**,
and the model uses `Nat`, where it is associative. So
`canonical_sum_is_order_insensitive` proves the exact-arithmetic skeleton
and explicitly **not** the hazard the invariant was written to defend
against. Closing that needs a Float model. Writing the theorem without
that note would have been the more dangerous outcome than not writing it.

### The attribution gate was reading the wrong column

`invariant-attribution.py` took `cells[3]` for every README row. After
`ROW` consumes the leading `| n |`, that is the claims column for a
6-cell Anneal row but the **trailing empty cell** for a 4-cell protocol
row. So all five protocol modules contributed **exactly zero claims**
while still counting as scanned rows — and the sweep reported
"0 unsupported" because it had nothing to check.

Supported claims: **130 → 159** on the column fix alone, **→ 178** with
the three new rows. Still 0 unsupported. This is the `I-FUSE-n` regex gap
one level in, and the same lesson: **a row whose claims cannot be located
is not a row that passed.** Zero unsupported is not evidence that every
claim was examined.

**Residual weakness, unfixed and recorded:** a protocol row's haystack is
its own `.lean` file, so those claims are self-witnessing. The gate
confirms the module names the ID it claims; it cannot confirm the module
proves anything about it. Only the Anneal rows get an independent
haystack (the target `.rs`).

### What this phase did NOT do

"Align the code to the proofs" is **not executable for these three
families** and was not attempted. All of `I-TQ`, `I-SE` and `I-DI` are
`Proposed` with enforcement UNVERIFIED; there is no existing
implementation to bring into line. Aligning code to them would mean
*implementing* ADR-045, ADR-048 and ADR-049 — three unreviewed Proposed
ADRs — which is a far larger decision than a verification phase should
take unasked. No production code was changed in either commit, so no test
fell over: `make verify` green (Tier 1, 251 BDD scenarios, all 7 Python
gates).

## Phase 22e — the 60-invariant Lean hole, measured and closed to 9 (2026-12-14)

Phase 22d gave the three newly promoted families their first proof. It did
not ask the obvious next question: **how many of the 211 invariants are
named by no Lean file at all?** The answer was **60**.

### The measurement

Comparing every `I-xxx` table row in `specs/invariants.md` against the IDs
named in `verification/protocols/*.lean` plus every
`verification/inplace_*/Spec.lean`:

| | morning | after 22e |
|---|---|---|
| Invariants named by some `.lean` | 151 / 211 | **202 / 211** |
| Families with zero coverage | 0 | 0 |
| Families fully covered | — | **17 / 22** |
| Protocol modules | 8 | **14** |
| Replayed theorems | 37 | **93** |
| Attribution claims supported | 178 | **228** across 38 rows |

The hole was concentrated: `I-NG` 13, `I-K` 12, `I-O` 5, `I-WA` 5, `I-DI` 4.
The `I-NG` and `I-K` families — the native gateway data plane and the entire
crypto envelope — were the two largest, and between them accounted for 25 of
the 60.

### What landed

Six modules, 148 theorems written, 55 added to `REPLAY_DECLS`:

| Module | Invariants | Theorems |
|---|---|---|
| `KeyEnvelopeSeparation.lean` | `I-K1/2/3/4/7/8/17/19`, `I-L7`, `I-T3`, `I-CC2`, `I-X1` | 20 |
| `NativeGatewaySemantics.lean` | `I-NG3/4/6a/6b/7/8/10/13/15/20/23/25` | 38 |
| `AdvisoryIsolation.lean` | `I-WA2/3/4/9/11` | 25 |
| `BootOrderAndPlacement.lean` | `I-DI1/3/5/13`, `I-CP-Move`, `I-SF8` | 22 |
| `CompositionOverlayAndCache.lean` | `I-CP2/9`, `I-CC8`, `I-L9`, `I-O8`, `I-PN2` | 19 |
| `AuditOrderingAndAvailability.lean` | `I-A6`, `I-N6`, `I-T4c`, `I-T7`, `I-CS3`, `I-O9`, `I-K12/18`, `I-D1` | 24 |

Full `make verify-lean` green: 24/24 Anneal units, receipts clean, **93/93
theorems replayed through `nanoda_bin`**, `0 sorryAx`, constructive axioms
only.

### The theorems worth naming

Three are trace properties that a per-call check could not give:

- `no_app_data_without_attestation_first` (`I-NG25`) — if the first frame on
  a cxi connection is not a valid attestation envelope, the connection never
  becomes established, however many frames follow. Absorption of `closed` is
  what carries it; checking each frame in isolation does not.
- `boot_opening_catalog_store_first_is_rejected` (`I-DI3`) — a boot sequence
  that opens a catalog-governed fjall store before reading policy is
  rejected whatever it does afterwards. The invariant constrains the
  sequencing in `runtime::start`, not any single call.
- `read_after_write_sees_the_write` (`I-CP9`) — a read immediately after a
  write sees it **even though the drainer has not run and redb does not
  contain it**. This is exactly the read-after-write race the overlay
  ordering exists to prevent.

Several are stated as *independence across two arbitrary values*, which is
stronger than the obvious formulation and much harder to satisfy by
accident: `advisory_failure_never_delays` (latency agrees across any two
`AdvisoryHealth` states, not merely "fast when healthy"),
`posix_handle_pinned_to_open_time_mode` (`I-NG6b`, agrees across any two
current namespace modes, so no flip is observable in either direction),
`threshold_changes_apply_prospectively_only` (`I-L9`), and
`ds_crash_recovery_is_a_noop` (`I-PN2`, agrees across any two crash counts).

`internal_wire_never_carries_plaintext` (`I-K2`) is proved over the whole
`Edge.isInternal` predicate rather than edge-by-edge, so an internal edge
added without an admission check cannot satisfy it. `I-K2`'s client-edge
exemption — narrowed on 2026-12-14 because as an absolute it contradicted
`I-PN3` — is recorded as its own theorem rather than left as an unstated
hole.

### The nine that remain, and why they are not a backlog

Each was examined and judged to have no state machine to prove:
`I-Auth2` (an optionality statement), `I-FUSE-5` (runtime thread placement
and naming), `I-FUSE-6` (a Rust trait bound the compiler already proves),
`I-K11` (explicitly a documentation claim — the content is the *absence* of
escrow), `I-K13` (PKI topology), `I-NG27` (architectural layering),
`I-O3` (trust-domain classification), `I-O4` (mechanism explicitly deferred
to the architect), `I-O7` (OS-level integrity monitoring).

Four of them (`I-FUSE-5`, `I-FUSE-6`, `I-K13`, `I-O7`) would be better served
by a falsifiable test than by a proof; `I-O4` cannot be served by either
until a mechanism is specified. **Do not read "202 of 211" as "9 proofs
outstanding."** `verification/README.md` §"Invariants deliberately not
mechanized" carries the per-ID reason.

### Why the family figure was retired as a headline

It moved twice in one day — 19 of 19, then 19 of 22 when 26 ADR-only IDs
were promoted, then 22 of 22 once modules 6-14 landed — without the evidence
underneath changing character at all. A number that round-trips from
"complete" to "complete" through a real regression is a number that was not
measuring the thing it was being quoted for. Every state file now leads with
the per-invariant figure and names the five partial families
(`I-NG` 29/30, `I-K` 18/20, `I-FUSE` 6/8, `I-O` 6/9, `I-Auth` 3/4).

### Standing caveats, unchanged

- **None of modules 6-14 is bound to production Rust by an Anneal unit.**
  Their whole contribution is Specified-and-Proven. A proof here still does
  not imply a caller.
- **Protocol-row claims remain self-witnessing.** The attribution gate's
  haystack for a protocol row is the module's own `.lean` file, so it
  confirms the module *names* the ID it claims and nothing more. Only the 24
  Anneal rows get an independent haystack.
- The audit-completeness theorems (`I-A6`, `I-N6`, `I-T4c`) are the weakest
  in the tree: they prove the specified record shape is complete and that no
  enumerated transition is exempt, not that the shipped emitter populates
  the fields. Both the module header and `INDEX.md` say so.
- Receipts were reverted again — the diff was pure `timingMs` and
  `captureSha256` churn, with every source digest still matching.

## Phase 22f — the theorem the invariants serve, stated; four spec gaps it exposed (2026-12-15)

**Why.** Phase 22e drove per-invariant Lean coverage to 202/211 and the
question that followed was what any of it was *for*. The 211 invariants
were a flat catalogue with no statement above them, so nothing could say
which ones were load-bearing, and the protocol modules were lemmas
without a theorem. The decision was to state the theorem first, in
`specs/`, before any further Lean work.

**What landed.**

- **`specs/theorem.md`** (new; read order position 3, between
  `domain-model.md` and `invariants.md`). Definitions D1-D14 (including
  the new *shard base* and *shard truth*), axioms (Ax-F failure model
  F1-F7, Ax-C, Ax-K, Ax-H), the theorem, seven safety clauses — (T)
  truth, (O) order, (D) durability, (R) reads, (I) integrity, (N)
  isolation, (A) accountability — and (P) progress, a lemma index, eight
  corollaries, and the gaps.
- **Lemma index: every one of the 211 invariants has exactly one role.**
  127 safety lemmas (T 11, O 11, D 21, R 22, I 5, N 45, A 12), 23 progress
  lemmas, 9 corollaries, 52 policy obligations. Checked by script: 211
  assigned, 0 unknown IDs, 0 duplicates. The assignment is a judgement and
  is stated as contestable per row.
- **Four gaps, resolved at the spec layer only:**
  - **G1** — (T) was false as written: `I-L4` (prune) contradicted `I-X3`
    and `I-V1` (reconstruct from deltas alone), all three Confirmed.
    Truth is now `(shard base, retained suffix)`; `I-X3`, `I-V1` amended.
  - **G2** — (D) did not cover the base, and its redundancy could not be
    restored. `I-L4` gains a precondition: the GC boundary advances only
    when the base is quorum-durable **and obtainable by a joining
    replica**; until then it does not advance. Not a new decision —
    ADR-040 (Accepted) §D6.1/§D6.2 already conditioned correctness on
    exactly this, and pruning shipped without §D6.2. Earlier ADR wins.
  - **G3** — (N) was overstated: `I-T1` now states the dedup-equality and
    length declassification that `A-K4` had already accepted.
  - **G4** — the failure model lived only in row qualifications; now
    Ax-F, and `I-L5` / `I-CS1` point to it.
- `ubiquitous-language.md` gains **GC boundary** and **Shard base**.
- Escalation `2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md`
  §5 records the spec-level answers to asks 1-5. **It stays open**: the
  construction (ADR-040 §D6.2) is unbuilt.

**Consequence, stated plainly.** Shipped pruning now violates `I-L4` as
amended. Stopping pruning until §D6.2 exists is an enforcement decision
for the architect; the spec no longer permits the current behaviour.

**What did not change.** No code, no ADR, no Lean, no invariant added or
removed (still 211). `theorem.md` §8 says no machine-checked statement of
the theorem exists, and that "202 of 211 named by a `.lean` file" counts
mentioned lemmas, not proven clauses.

**Checks.** The seven Python gates of `make verify` were run and pass.
Its Rust targets (fmt, clippy, test-fast, arch-check) were not run: no
code changed, and no gate reads `theorem.md`. The lemma-index completeness check is a
scratch script, not a gate: nothing yet fails if an invariant is added
without a role.

## Phase 22g — Proposed ADRs and leftover spec items, settled against the theorem (2026-12-15)

**Why.** With `specs/theorem.md` stated (22f), every open spec item could be
judged by one test: which clause does it serve, and does it falsify one.

**The theorem itself was wrong twice, and is amended (its §7 G5, G6).**
- **G5** — (D) required every acked delta to be in the log or the base.
  Under ADR-047 — built — an S3/native write lives only in the intent set
  between ack and incorporation. The truth is now a triple with the intent
  set; (O) states perspective-order incorporation; (P) requires it in
  bounded time.
- **G6** — (A) quantified over an undefined "security-relevant" and
  contradicted ADR-057 R1/R2. `E_sec` is now a closed, enumerated set, each
  class pinned to its lemma, and (A) requires recoverability from the audit
  log or the truth. This resolves the catalogue's Layer-2 "audit event
  enumeration" item.
- New corollary **C9**: placement is invisible to the truth.

**ADRs (counts re-measured: 45 Accepted, 6 Proposed, 1 Rejected).**

| ADR | Outcome |
|---|---|
| 047 | **Accepted.** §6's POSIX pending-intent read struck as superseded by its own Rev-2 F-3. `I-L2`'s stale "synchronous form" note corrected; `I-L2`, `I-CS1` → Confirmed (gate-2 owed) |
| 025 | **Accepted.** Built; adversarial addendum resolved |
| 048 | **Rev 2, still Proposed.** Location moved from each composition's `chunk_refs` to one per-chunk record keyed by `chunk_id`; per-pool single-writer compactor. Rev 1 let one shard evict bytes another shard still referenced under cross-tenant dedup — a clause (I) failure. `I-SE1`, `I-SE4` restated |
| 051 | **Rev 2, still Proposed.** Rev 1's derived attribution was empty at `refcount == 0`, so it vetoed nothing. Attribution now recorded at release (`released_by`); interim enforcement is its own Alternative C |
| 050 | **Rev 2, still Proposed.** Adopts `I-D2`'s lifecycle; `Draining` → `Evacuating` is a semantic change, not a rename. `fragment_count`; lifecycle in control-plane Raft; `Removed` terminal |
| 043, 045, 049 | Unchanged. 043 awaits the owner's call on its FIPS item B; 045 and 049 are policy (Π) with open escalations or reviews |

**Hygiene.**
- `I-B1..B4` and `I-C9` citations replaced in `docs/security/model.md`,
  `docs/architecture/formal-verification.md` and `enforcement-map.md`; the
  catalogue notes record both as resolved. `verification/README.md` was
  deliberately not touched.
- Every escalation now carries a status line: **15 open, 11 closed or
  superseded** (counted by script). Five changed state in this pass: the
  ADR-042 handoff and ADR-047 committer deliberation closed as consumed; the
  2026-05-30 perf analysis and `audit-emission-gap` superseded; the ADR-038
  gate-1 request closed as a moot blocker, with the note that the review it
  asked for has no recorded output.
- Pin-TTL defaults classified Π (waits on measurement). The five Unknown
  assumptions are not axioms of the theorem; recorded in `assumptions.md`.

**Checks.** The seven Python gates pass; the lemma index still assigns all
211 invariants exactly once; `make docs-sync` copied the five changed ADRs.
No code, Lean or `verification/` file changed.

**Left open, deliberately.** Every rev-2 ADR still owes adversary gate-1;
ADR-047 owes gate-2. Shipped pruning still violates amended `I-L4`. ADR-057
R4 (post-shred cache wipe) is decided and unbuilt, which leaves clause (N)'s
shred condition unmet in production.

## Phase 22h — every Proposed ADR settled: all accepted, none rejected (2026-12-15)

**Decision.** The owner asked for accept-or-reject on the six remaining
Proposed ADRs. Each was judged by `specs/theorem.md`: reject if it falsifies
a clause and cannot be amended not to. None did after amendment, so all six
are **Accepted**. ADR count re-measured: **51 Accepted, 0 Proposed, 1
Rejected**. This is not a rubber stamp — five of the eight ADRs settled in
22g–22h were changed to pass, and every acceptance below carries a condition.

| ADR | Accepted with |
|---|---|
| 043 | FIPS evaluator reference (item B) re-scoped: it gates enabling `fips` in a shipped build and any FIPS-validated claim, not the policy. FIPS is opt-in and off by default |
| 045 | Its §D6 adversary review was done 2026-05-27 (3H + 4M, none blocking); the "awaiting review" status had been stale for six months. Review resolutions binding on §D6; `I-TQ5`/`I-TQ6` promote with the implementation |
| 048 | At rev 2 (22g). Rev 1 was measured correctness-neutral on the hot path. Whether the code follows rev 1 or rev 2 is not checked |
| 049 | **Rev 7**: escalation Q2 decided — a tier path must lie on persistent storage. The reference compose deployment runs as root, so the resolver put inline objects in the container's writable layer and an ordinary redeploy lost acknowledged data: a clause (D) violation inside the failure model. Q1 decided — inventory and mark (`usable: bool`). Gate-1's rev-4 condition (Q22–Q38 in code) stands |
| 050, 051 | At rev 2 (22g). They are the only constructions for Confirmed `I-D5` and `I-C2b`; rejecting them would leave both with no mechanism |

For 048, 050 and 051, adversary gate-1 on the rev-2 changes is still
required before implementation; each status line says so. Acceptance
settles design, not enforcement.

**Knock-on.**
- 24 invariant rows (`I-TQ1..4`, `I-SE1..6`, `I-DI1..13`, `I-CP-Move`)
  moved from Proposed to Confirmed, citing the owning ADR's acceptance.
- `theorem.md` Ax-F4: the loss window is per tier (ADR-049 §D4.6, `I-DI11`).
- Escalations: `2026-05-31-tiered-storage-three-tier-and-slab-ec` closed
  (consumed); the ADR-049 resolver escalation is now open for enforcement
  only. Count: **14 open, 12 closed or superseded**.
- `CLAUDE.md` and `INDEX.md` no longer say modules 6-8 rest on Proposed
  ADRs. The three `verification/protocols/` headers that say so are
  corrected in a separate commit, because `verification/` changes run
  `make verify-lean` and carry no footer.

**Checks.** Seven Python gates pass; lemma index still 211/211; mirror
synced. No code changed.

## Phase 22i — the theorem's own statement re-read adversarially: eleven defects fixed in place (2026-12-15)

**Why.** Asked whether the theorem was complete and sound, a re-read found
that it was neither. These were not lemma gaps like G1–G6: the statement
itself said something false, unprovable or empty.

**What was wrong, and the fix (theorem §7 G7–G17).**
- **False:** (N) demanded exact equality of observations, which
  encryption makes false (G7 → computational indistinguishability). (D)
  tested "δ's effect is in κ", which an overwrite makes false (G8 →
  membership in the logical log). (R) forbade the bounded-stale 404 that
  Confirmed `I-CS2` and ADR-014 permit (G9 → "not found" must be backed by
  a prefix at or above the floor). (I) let a chunk be reclaimed while an
  unexpired pin still referenced it (G10 → `Live(t)`).
- **Unprovable:** (P) under F5's unbounded delays contradicts FLP (G11 →
  Ax-S, partial synchrony).
- **Empty:** (T)'s first line was D6's definition (G12 → refinement via an
  abstraction function). (P) was satisfied by rejecting every request
  (G13 → valid requests must succeed).
- **Missing:** shard split and merge preserving state (G14), decryptability
  of durable data (G16), and the declassification `A-K4` already accepts
  (G17 → D12 declassifies `H(p)`).
- **Against the code, not the clause:** G15 — the built ADR-047 ancient
  cutoff drops re-gathered intents during leader recovery. If an acked,
  never-incorporated intent can reach it, the shipped path violates (D).
  **Not checked** whether it can; owed to ADR-047 gate-2.

**Owed as a result.** A lemma stating that system key material is durable
(G16) — none exists; `I-K6` covers rotation only. The lemma index is
unchanged (211/211), but `I-V4` is now load-bearing for (I) as well as (R).

**Also this phase.** The theorem is published in the book as
`docs/architecture/theorem.md`, an mdbook `{{#include}}` of
`specs/theorem.md`, so the published copy cannot drift. The book was built
locally and the page renders. The Lean module 6–8 headers were
committed (`e35f8670`) after `make verify-lean` passed: 24/24 Anneal
units, 93 protocol theorems, 0 sorry. Its first two attempts failed on
the environment (`cargo-anneal` not on `PATH`, then the `/tmp` quota)
before checking any proof.

**Checks.** Lemma index 211/211; `mdbook build` renders the page,
including G17 and Ax-S. No code changed.

## Phase 22j — the theorem made consistent with itself (2026-12-15)

A consistency pass — clauses against each other and against Confirmed lemmas, not against code, since the theorem describes the target — found nine conflicts (theorem §7 G18–G26), all fixed in place. Two reach outside the theorem: the control-plane log is now part of the truth (D5b), and ADR-057 R1 is narrowed to rev 3, because `I-A4` (Confirmed) requires an audit record before a split's log entry is pruned or its shard retired, which R1 had waived. One new constraint is not checked against shipped configuration: `min_acks ≥ ⌊RF/2⌋ + 1` (G25), which RF=N with a small `min_acks` would break.

**Checks.** Lemma index 211/211; `adr-mirror`, `adr-impl-refs` and `invariant-attribution` pass after `make docs-sync`. No code changed.

## Phase 22k — the docs audited against what ships, and rewritten to say it (2026-12-15)

**Why.** The theorem gave the docs a standard to be read against, and the
owner noted they were stale. Four read-only auditors covered the 44
hand-written pages (guide/API, admin/operations, architecture/security,
performance) against code and specs; the same four then applied their own
findings under one rule set. The two Background pages (design
conversation, prior art) were left as historical records.

**What the audit found.** Not staleness, mostly: across all four areas
the docs described specified behaviour as shipped. Eleven code defects
were verified against source by the orchestrator and recorded in
`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`;
seven of them violate safety clauses (S3 unauthenticated; NFSv4
`FILE_SYNC` for buffered data; plaintext unauthenticated Raft; in-memory
audit log; fixed-key key manager; crypto-shred with no caller; CRL
ignored; the ControlService role check defaulting to admin; `kiseki-admin`
unable to authenticate). Fifteen more are recorded there as reported and
not re-verified.

**What changed in the docs.** 43 pages, ~4,000 lines added, ~3,000 removed.
Each page now says what ships first, marks the rest "Specified, not
built / not enforced" with its invariant or ADR, and carries a warning
where a reader could lose or expose data. Rewritten rather than patched:
S3, NFS, FUSE, Python SDK, client cache, gRPC, backup/recovery, cluster
management, key management, troubleshooting, the ADR-049 runbook. The
performance pages carry the retracted "two binders" correction and an
RF=N banner; their capacity tables are labelled as the RF=3 design target
pending the architect's answer on whether RF=N is deliberate.

**Theorem.** Published as `docs/architecture/theorem.md`, an mdbook include
of `specs/theorem.md`. A correctness pass — each clause against the
Confirmed spec — found four overclaims (G27–G30): content-defined
chunking leaks chunk lengths, which no assumption accepts; opted-out
tenants still reveal intra-tenant equality; the POSIX read floor omitted
`I-V3`'s read-your-writes; and (A) ignored `I-A5`'s audit-gap safety
valve, the one place the spec deliberately trades a safety clause for
progress.

**Links.** 114 links from `docs/` to files outside the book's source
(specs, verification, crates) were rewritten to GitHub URLs; several
were already broken on the published book. They point at `main`, so
they resolve once this branch merges.

**Checks.** `mdbook build` — no warnings outside the ADR mirror's
pre-existing ones; every out-of-book link target exists; every
intra-book anchor resolves (script-checked against mdbook's slugs, one
stale anchor fixed); the seven Python gates pass; lemma index 211/211.
No code changed. The docs were not checked against a running cluster —
every claim rests on reading source.

**Owed.** Architect: the escalation's asks, and whether RF=N is
deliberate. Analyst: an assumption accepting G27's chunk-length leak, or
a padding rule; a lemma for durable system key material (G16).
Spec-side text the docs pass could not touch: `ubiquitous-language.md`
still describes Rabin chunking as the shipped behaviour,
`enforcement-map.md:341` calls the audit log a Raft shard,
`specs/findings/ADVERSARY-SWEEP.md:22` marks Raft transport security
done, and `verification/README.md:199` implies protocol modules 1–5 are
bound to production code.

## Phase 23 — mechanize the theorem (plan, adopted 2026-12-15)

**Why.** `specs/theorem.md` §8: no machine-checked statement of the
theorem exists. Three reading passes found G1–G30. Two questions are
beyond reading: **satisfiability** (can any system meet every clause at
once?) and **derivation** (do the safety lemmas imply the clauses?). The
14 protocol modules prove lemma-level facts over models connected to
nothing. This phase mechanizes the theorem, makes the lemma index
machine-checked, and makes each existing module bridge into the proof or
retire. The owner set it as one end-to-end run with no deviation.

**Scope.** Specs and `verification/` only. No Rust in `crates/` is read or
edited. No `*_kernel.rs` or Anneal unit changes. `make verify-lean` and
`kernel-coverage.py` touch `crates/` mechanically, and their results must
not change. Enforcement questions stay owed: G15, G25 and the 2026-12-15
escalation.

**Rules, fixed before the work starts:**

1. **Specs are ground truth.** If a clause will not prove from the lemmas,
   the spec is fixed (`theorem.md` / `invariants.md`, recorded as G31+ in
   the same turn). A Lean statement is never weakened to make a proof go
   through.
2. **Constructive only.** Axioms are limited to `{propext, Quot.sound}`:
   no `Classical`, `axiom` or `sorry`. Predicates are `Decidable` where
   proofs case-split. Core Lean only, no Mathlib, as in the existing
   modules.
3. **Lemmas are hypotheses, not axioms.** Each safety lemma is a `Prop`
   named after its ID (`I_L4`), with a docstring quoting its
   `invariants.md` row verbatim. A clause theorem takes as explicit
   arguments only the lemmas its proof uses.
4. **The lemma index is derived from the proofs.**
   - Each safety lemma's role is a clause whose proof uses it.
   - Use is checked by the compiler. A spike on 2026-12-15 confirmed that
     Lean 4.35.0 with `-DwarningAsError=true` rejects an unused theorem
     hypothesis via `linter.unusedVariables`.
   - An unused safety lemma becomes **ρ (refinement)** if it refines a used
     lemma for a specific surface, with §5 recording which one. It becomes
     **Π** if it is policy or a tunable. It is deleted only if it is
     neither. *(Owner's decision, 2026-12-15. §8's "Π or nowhere" is
     amended once, and §5 gains a ρ row.)*
   - A hypothesis a proof needs that no invariant supplies becomes a new
     invariant. G16, durable system key material, is expected first.
     Counts are re-derived.
5. **No vacuous truth.**
   - The reference model satisfies every lemma hypothesis, not only the
     clauses.
   - Witness executions contain an ack, a successful read, a prune that
     advances `b`, a split, a pin, a crypto-shred and an audit gap.
6. **Each existing module bridges or retires.**
   - A bridge is a refinement map from the module's model into the
     abstract one, plus a proof that the module's result implies an
     abstract lemma.
   - A Π-module stays only if it proves its rule falsifies no clause.
   - Retiring a module removes it from `verify.sh`, `AllProtocols`, the
     README and every count. A drop in coverage is reported, not hidden.
7. **Working practice.**
   - Lean commits carry no Claude footer.
   - Builds use `TMPDIR=$PWD/target/test-tmp`.
   - State is re-read every 1–2 steps, and each decision is recorded in the
     turn it is taken.
8. **The only stop:** a conflict between two Confirmed invariants that
   neither "specs over ADRs" nor "earlier ADR wins" decides. That gets an
   escalation and a question to the owner. Every other finding is
   resolved by rules 1–6 and the work continues.

**Phases.** Everything lives in a new `verification/theorem/` directory,
compiled by `verify.sh` in the protocol loop.

| Phase | Content | Exit |
|---|---|---|
| A | `Model.lean` (D1–D15); `Failure.lean` (Ax-F, Ax-H, Ax-S as hypotheses); `Clauses.lean`, one tagged `def` per line of every §4 block, kept in step by a new gate `theorem-sync.py`; `Reference.lean`, an idealized N-replica cluster proving (T)(O)(D)(R)(I)(A) on every trace in F, plus the rule-5 witnesses | Builds warning-free; 0 sorry; allowed axioms only; nanoda replay; any unsatisfiable line fixed as G31+ |
| B | `Lemmas.lean`, the 82 T/O/D/R/I/A-row lemmas; `Derivation.lean`, `clause_T … clause_A` from the lemmas they use; the reference satisfies every lemma; gate `lemma-index.py`; ρ/Π reclassification; bridges or retirement of the 14 modules; `invariant-attribution.py` stops counting a hypothesis as coverage | As A, plus `lemma-index` green and coverage re-measured |
| C | `Crypto.lean`: (N) symbolically, with opaque `Enc`, equality-revealing `H`/HMAC tokens and D12 (a)–(c) as the declassified fields, plus the shred line; the 45 N-row lemmas through B's machinery; computational soundness stated in §8 as an **assumption**. `Progress.lean`: (P) stated and typechecked, **not proved**. `Theorem.lean`: `kiseki_safety` and `reference_satisfies_all` | As B; §8 rewritten as proven / assumed / stated |

**Integration, in each phase.** New theorems go into `REPLAY_DECLS`, and
the umbrella gets their `#print axioms`. CI jobs are not renamed, because
ruleset `main-2` requires them by name. The new gates run inside the
existing "Proof Claims Match The Specs" job and the Makefile `check:` line.
Re-derived after each phase: `verification/README.md`,
`docs/architecture/formal-verification.md`, the CLAUDE.md counts and
`specs/fidelity/INDEX.md`.

**Verification.**
- `make verify-lean` passes, with Anneal receipts unchanged.
- All gates pass.
- Negative tests show each gate bites; each is reverted after it is
  observed failing:
  - remove a clause tag;
  - add an unused hypothesis;
  - put an ID in the wrong role.
- `mdbook build` renders theorem.md through its include.
- Commit per phase, push, open a PR to `main`, and merge if green.

## Phase 23a — the statement and its satisfiability, machine-checked (2026-12-15)

**What landed.** `verification/theorem/`: 9 modules, about 2,400 lines.
`verify.sh` compiles them with `-DwarningAsError=true`, after the protocol
modules.

| Module | Content |
|---|---|
| `TheoremModel` | D1–D15: deltas, a total `apply`, `fold`, shards with log / `b` / base / intents / replicas / audit watermark, groups, pins, derived stores, keys, events and audit records, reads and answers, the label alphabet, and executions as `Nat`-indexed traces |
| `TheoremFailure` | F as `F2 ∧ F3`. The header says why F1, F4, F5 and F6 add nothing at this abstraction, and why F7 is unrestricted |
| `TheoremClauses` | one `def` per §4 line, each tagged `-- spec:` with the line's normalized text |
| `TheoremReference` | the reference system: a guard per label (`enabled`) and a transition (`rstep`) |
| `TheoremInvariant`, `TheoremPreservation` | an inductive invariant over the reference, and a proof that every label preserves it |
| `TheoremSatisfiable` | `reference_satisfies`: every reference execution in F satisfies (T)(O)(D)(R)(I)(A) |
| `TheoremWitness` | `witness`: a concrete such execution that acks, reads `ok`, prunes past a stalled audit consumer with a gap record, pins, splits a shard and destroys a tenant key |
| `TheoremAll` | the umbrella that `verify.sh` exports for the replay |

**Checks that ran.**
- Both theorems are in `REPLAY_DECLS`.
  - The array now has 95 entries: 93 protocol theorems and 2
    `Kiseki.Theorem.*`.
  - The two theorems use only `[propext, Quot.sound]` and pass the
    `nanoda_bin` replay.
- `verify.sh --protocols-only` passed: 95 declarations audited, replay
  passed.
- New gate `theorem-sync.py`: 23 §4 lines, 20 stated and 3 deferred to
  Phase C (the two (N) lines and `π_adm`).
  - It runs in `make check` and in the "Proof Claims Match The Specs" job.
  - CI job names are unchanged.
- Negative tests, each observed failing and then reverted:
  - an untagged line fails the gate;
  - an orphan tag fails it;
  - `--final` fails on the 3 deferred lines;
  - swapping a theorem's `#print axioms` for `Classical.em` fails
    `verify.sh`'s audit.
- The other 7 Python gates are unchanged:
  - kernel coverage 119/145;
  - attribution 228 / 0 / 0;
  - unit integrity 24/24;
  - unbound steps 1877;
  - self-witnessing 0;
  - adr-impl-refs and adr-mirror OK.
- The 202-of-211 attribution figure is unchanged by construction: every
  invariant ID the theorem files name is already named by another `.lean`
  file.

**Spec defects found by stating the lines** (fixed in `theorem.md`, §7):
- G31: the no-second-truth line was false for lagging views.
- G32: D4 was wrong for shards created by a split or merge.
- G33: (A) said "three ways" and listed four, and its route (c) excluded
  intents.
- The (A) block's last line was also split into a `π_t` line and a `π_adm`
  line.

**Two constructivity traps**, recorded because the next phases will hit
them again:
- Core's `List.take_add` depends on `Classical.choice`.
  `TheoremPreservation.take_add_c` re-proves it by induction.
- `simp` closing `(x == x) = true` on `Nat` pulled in `Classical.choice`.
  `Nat.beq_refl` does not.

Neither appeared as a compile error. Only `#print axioms` caught them, at
the top theorem; each was then bisected across all 69 lemmas.

**What this does not establish.**
- The reference system is idealized: one logical log per shard, every
  replica equal to it, and reads at the full log or `unavailable`. It
  shows the six clauses can be met together. It does not show that a
  replicated system with real quorums meets them, and it says nothing
  about the code.
- The witness does not exercise the intent path (`ackIntent` then
  `incorporate`). Its ack is synchronous, because a concrete trace through
  `incorporate` needs the elaborator to reduce `mergeSort`, which is
  defined by well-founded recursion and does not reduce. The universal
  proof covers the intent path; the witness does not.
- Derivation (Phase B), (N) and (P) (Phase C) have not started.
- `make check`'s Rust targets (fmt, clippy, Tier 1) were not re-run for
  this phase, because no Rust changed. CI runs them.

## Phase 23b — the safety clauses derived from the lemmas (2026-12-15, in progress)

**What landed** (`c0f2abb5`, `b4741887`):
- `TheoremLemmas.lean`: 32 lemmas. It is generated by `gen_lemmas.py`, and
  each lemma's docstring is its `invariants.md` row verbatim
  (`--check` fails on drift).
- `TheoremDerivation.lean`: `clause_T` … `clause_A`, plus
  `safety_from_lemmas`. Each clause takes exactly the lemmas it uses, and
  the build's unused-variable linter enforces that.
- `TheoremRefLemmas.lean`: `reference_lemmas`. The reference system
  satisfies all 32 lemmas, so the derivation is not vacuous (rule 5).

**Decisions taken in this phase:**

1. **A lemma is its row's reading in the abstract model.**
   - Temporal clause lines get per-step lemmas, and the derivation does
     the induction. This covers (O) append-only, (D) ack, chunk durability
     for (D) and (I), the (R) object floor, and (A).
   - State-predicate lines get the predicate itself, and the derivation is
     close to restatement. This covers (T) refinement, (D) decryptability
     and (I) prune.
   - `theorem.md` §8 says this.
2. **Model changes the lemmas forced:**
   - an `emit` label, so every `E_sec` class can occur, which makes the
     per-class audit lemmas necessary rather than vacuous;
   - per-read `pref` and `compFloor`, so I-K9's `max` is part of the
     clause;
   - `Cfg.tenantExport`, so I-A2 constrains π_t instead of a hard-coded
     filter. `reference_satisfies` now takes `tenantExport = exportFor`;
   - topology changes restricted to split or merge (I-L15).
3. **G34: four missing lemmas became invariants.** They are I-L17 (split
   preserves state), I-L16 (at-most-once append, perspective order,
   intent-free retirement), I-V5 (the presented-perspective floor) and
   I-A7 (audit of key lifecycle, policy, admin access and topology).
   The catalogue is now 215.
4. **Role moves:** I-L3 T→O, I-L14 O→T, I-V4 R→I.
5. **ρ, as the owner decided:** 46 safety IDs now state rules *below* the
   abstract model (caches, hydrator, wire protocol, devices, chunk
   content). Each names the lemma it refines (`X→Y`), and the gate checks
   that Y is a used lemma.
   - ρ invariants stay requirements. Their refinement is **not** proven
     except where a bridge does it.
6. **Seven IDs moved to Π:** I-C4, I-C6, I-C7, I-DI11, I-T6, I-SF6 and
   I-A5. I-A5 is a permission (the safety valve), and a permission is not
   a lemma.
7. **I-L5 restated constructively.** The step form is "referenced after
   ⇒ referenced before ∨ durable after", because a case split on
   "referenced" (an unbounded `∃`) needed `Classical.choice`. This is not
   a spec change: the Lean reading changed, not the row.
8. **Coverage is now computed, not hand-measured.**
   `invariant-attribution.py --coverage` excludes `verification/theorem/`
   by rule, because a hypothesis naming an ID assumes it. Result: 202 of
   215. The four G34 IDs are named only as hypotheses, so they are
   uncounted.
9. **Bridges (rule 6).** `TheoremBridge.lean` provides the bridge base,
   `GuardedReference` and `policy_falsifies_no_clause`: any guard on
   reference steps falsifies no clause.
   - A bridge must map the module's model into the abstract one and prove
     a lemma **from the module's own theorems**.
   - A Π bridge must show its guard is not vacuous.
   - Four delegates review the 12 modules that claim (T)–(A), ρ or Π
     IDs.
   - KeyEnvelopeSeparation and AdvisoryIsolation (mostly (N)) wait for
     Phase 23c, because (N) is not stated yet.

**Checks that ran:**
- `lemma-index.py` is green. Negative tests, each observed failing and then
  reverted:
  - an ID in the wrong row;
  - a ρ entry naming an unused lemma;
  - a drifted invariant row.
- An unused hypothesis added to `clause_I` was rejected by the build.
- Axioms are `[propext, Quot.sound]` for `safety_from_lemmas` and
  `reference_lemmas`.
- `verify.sh --protocols-only`: 97 declarations audited, and the replay
  passed.

**Bridge verdicts under rule 6, recorded as each was decided:**

| Module | Verdict | What the bridge proves, from which module theorem | Condition / limit |
|---|---|---|---|
| DecoupledAckRaft | **BRIDGE** | `I_L3` (`committed_log_entry_immutable`); `I_L5` (`step_preserves_invariant`); `I_CS1`'s ack conjunct (`posix_sync_commit_immediately_visible`); the watermark half of `I_V2` (`step_preserves_invariant`) | Covers POSIX (sync) acks only. **I-L1 and I-L2 were not supported** (the module had one log and no replicas, and `step` never acked); **Phase 23f supports both**, see there. The module has one committed log and no replicas, and `step` never changes its `IsWriteAcked`. The quorum theorem meets `Cfg.maj` (F2), and that is not a lemma |
| ChunkRefcountConvergence | **BRIDGE, conditional** | `I_C2` (`gc_eligible_iff_zero_net_refs_and_no_holds`) | Goes through the relation `Coupled`. Its four fields are implementation obligations, and the module does not prove them. `I_C2b` follows from the definition of `isGcEligible` alone, so it does **not** count as proof-backed. I-C1 has no target, because the model has no chunk content |
| BootOrderAndPlacement | **BRIDGE, conditional** | `I_X3` across a keyspace re-open (`cannot_move_while_prior_path_nonempty`). Without the guard, `I_X3` fails (`move_without_guard_falsifies_I_X3`) | Three facts about the disk (`Keyspace.Faithful`) are hypotheses. The claim it bridges is I-CP-Move, not I-CP1. The Π claims I-DI1/3/5/13 and I-SF8 stay unbridged: I-SF8 refuses inline writes only, so it guards no abstract step |
| BlockJournalCrash | **RETIRE** | — | An allocation bit records space, not durability. Mapping it to `durable` would invent a placement the module does not have. I-C8's own row says the journal-replay path has no production caller |
| TierQuotaAccounting | **RETIRE** | — | It has no admission decision: `resolveTier` admits every write, so a guard built from it is `True`. I-TQ3 is a signal, not a refusal. Several of its theorems are trivial (`x - x = 0`, congruence) |
| DeviceInventoryBudgets | **RETIRE** | — | The only candidate guard is the I-DI9 apply gate on `.policy` events, and it contradicts (A): denials are audited too. Everything else in it lies below the model |
| HydratorCompactionGap | **BRIDGE** | `I_X3`, with `b` read as the store's watermark (`batch_commit_preserves_replay_prefix`); `I_V2`'s view conjunct | `b` = watermark is (T) line 1's own reading, and whether the build's GC boundary equals it is an enforcement question. Its proof also exposed G35c (I-CP6). **I-V1, I-CP4 and I-CP6 are not supported.** The module has no `b`, no LRU cache, and a promotion that only touches counters. Its labels were wrong: the theorem tagged I-CP4 proves I-CP5b's rule, and the one tagged I-CP5b proves I-CP5's |
| CompositionOverlayAndCache | **BRIDGE** | `I_V2` views for the overlay store (`read_after_write_sees_the_write`); `I_L3` for I-L9 (`threshold_change_leaves_existing_delta_untouched`) | The I-L9 bridge is weak: the module defines the threshold change as the identity. **I-CP2 and I-O8 are not supported.** The model has one store per shard by type and no mmap |
| TopologyDrainAndMerge | **BRIDGE** | `I_N3`'s quorum conjunct (`stepMigration_preserves_rf_floor`), on crash-free traces | **I-L14, I-L15, I-N5, I-SF5 and I-SF6 are not supported.** The merge theorem proves only that the result is sorted, and `[]` is sorted. The split theorem is about key ranges. The I-N5 floor restates its hypothesis. `I_N3` (majority) is weaker than its row (RF ≥ 3). The derivation needs only the majority, and the RF floor above it is policy |
| SlabCompactorTiering | **BRIDGE** | `I_C2` and `I_V4`, unconditionally (`cold_flip_implies_slab_durable`, `evict_implies_cold_and_durable`, `slab_deletable_head_unreferenced`) | The ρ targets were stale (G35b). **I-SE2 is not supported:** migration is atomic in the module. I-SE5 (Π) has no non-vacuous guard |
| NativeGatewaySemantics | **BRIDGE, after a module fix** | `I_V5` for I-NG3 (`follower_behind_own_fsync_routes_to_leader`); `Recorded .policy`, which is `I_A7`'s second conjunct, from the fixed `proto_boundary_rejection_audits_once`; `I_NG7`; `I_NG23` with renewals excluded | The module claimed zero audit events on a proto-boundary rejection, against the I-NG7 row. That theorem is replaced, because specs win. The first map, native reads as POSIX against `I_CS1`, contradicted I-CS1 itself and is deleted (G35a). The `I_NG7` and `I_NG23` bridges are weak: the map does the appending. **I-NG6a/b, I-NG10, I-NG12 and I-NG13 are not supported** |
| AuditOrderingAndAvailability | **RETIRE** | — | Its A, ρ and D claims have no honest map: its theorems are field flags of constant records, `rfl` on a mode enum, and `Nat.le_total`. Its remaining claims are P and C, and Phase 23c only *states* (P), so it could never be bridged |
| KeyEnvelopeSeparation, AdvisoryIsolation | **DEFER to Phase 23c** | — | Mostly (N), which is not stated yet |

To retire a module, remove it from `verify.sh`, `AllProtocols.lean`, the README and every count, and report the drop in coverage (rule 6).


**Lean defects found by bridging (not spec changes):**
- **`I_NG23` was stronger than its row.** It required route (a) for renewals, which I-NG23 and the E_sec table send through (b).
  - The model now splits `Cls.lease` from `Cls.leaseRenewal`.
  - `I_NG23` is now `Recorded E .lease ∧ RecordedOrAggregated E .leaseRenewal`.
  - `recorded_all` and `clause_A` now carry both routes.
- **Claims were trimmed.** A module's README row now claims only the IDs a bridge supports, plus the N, P and C IDs deferred to Phase 23c. The coverage figure moves with it.

**Spec decisions:** G35a–c in `theorem.md` §7.
- I-NG3→I-V5.
- I-SE1/2/4→I-C2.
- I-CP6 amended: after the retry budget the hydrator alarms and keeps retrying, and never advances.
- ADR-040 is escalated as the wrong layer (`specs/escalations/2026-12-15-hydrator-exhausted-retries-advances-past-an-acked-write.md`).
- No stop condition arose. Every conflict was Proposed against Confirmed, or spec against ADR.

**Checks run at the end of Phase 23b (2026-12-15):**
- `make verify-lean`: exit 0. Anneal ran 24/24 units. 100 declarations were audited (71 protocol, 4 theorem, 25 bridge) with 0 `sorryAx` and axioms ⊆ {propext, Quot.sound}, and the `nanoda_bin` replay passed. The receipt churn touched capture and timing fields only, and the receipts were restored.
- All nine Python gates are OK:
  - kernel coverage 119/145;
  - attribution 180/0/0 across 34 rows;
  - unit source integrity 24/24;
  - unbound steps 1877;
  - self-witnessing 0;
  - adr-impl-refs;
  - adr-mirror;
  - theorem-sync 20 + 3 deferred;
  - lemma-index.
- `gen_lemmas.py --check` is OK, and `mdbook build` is OK.
- **Not run:** the Rust targets of `make check`. No Rust changed; CI runs them.

**Coverage after the review:**
- 160 of 215 invariants are claimed by a gated row. Before the review the figure was 201.
- 180 of 215 are named by some `.lean` file. Before the review it was 202 of 211.
- `I-TQ` and `I-DI` have no claim at all.
- The 55 unclaimed IDs are 9 deliberately not mechanized, 4 from G34, and 42 dropped by the review.

## Phase 23c — (N) symbolically, (P) stated, the theorem as one statement (2026-12-15, complete)

**Spec decisions taken before any Lean (rule 1):** `theorem.md` §7 G36a–d.

- D12 (a) now covers every plaintext length. It previously stopped short of
  `I-T1`.
- The client-edge exemption is now in the formula:
  - D10's `keys(P)` includes authority;
  - D11 adds `obs_P^{∖t}`;
  - line 1 uses `obs_P^{∖t}`.
- `β` now covers `I-CC12`'s cache wipe.
- Ax-C now requires encrypted links, so `I-PN7`'s plaintext fallback is
  outside the theorem.

None of these weakens (N) as the prose meant it. Each makes the formula
say what the prose already said, or names a mode the prose never covered.

**Design of the symbolic layer (`TheoremCrypto.lean`), decided now:**

- **Content is a separate layer.** The abstract model's `Delta` carries
  no content. A `SecExec` adds four things to an `Exec`:
  - the artifacts each principal can observe at each time, as symbolic
    terms over plaintext *references*, tagged by location (device, wire,
    edge, telemetry, audit, client cache);
  - each principal's base key material;
  - the content parameters `len`, `H`, `Hm`;
  - the dedup policy.

  A content assignment `C : PRef → Nat` instantiates the plaintexts.
  `E ≈_t E'` is the same `SecExec` under two assignments that agree off
  `t` and on D12 (a)–(c).
- **Observation.** `view` opens a seal only under a key the principal
  knows. Otherwise it shows (key name, nonce, length). Knowledge is the
  base keys closed under unwrapping observed artifacts, to any depth.
- **`≈_c`, read symbolically,** is equality up to renaming of
  keyed-MAC values. The observations must be equal once MAC values are
  erased, and the MAC values must have the same equality pattern. That
  is the symbolic analogue of computational indistinguishability for
  PRF outputs.
- **Symbolic Ax-C is a hypothesis of the clause, never a Lean axiom.**
  `H` and each `Hm t` are injective, which is collision resistance read
  symbolically. One consequence: under (b), a default-dedup tenant's
  chunk contents are fixed by their IDs. The symbolic (N) therefore
  claims nothing about them, which is D12's own "confirm a candidate
  plaintext".
- **Not modelled, and stated in §8 as assumptions:**
  - computational soundness of the symbolic reading;
  - nonce uniqueness;
  - timing.

**Decisions taken while deriving (N), 2026-12-15:**

- **Twelve lemmas derive (N) and the `π_adm` line.** They are
  generated into `TheoremNLemmas.lean` by `gen_lemmas.py` from the
  verbatim rows. Each reading is a placement rule.
  - Where plaintext may lie, one location per row:
    - device: `I-K1` (chunks) and `I-L7` (payloads);
    - wire: `I-K2`;
    - client edge: `I-Auth1`;
    - telemetry: `I-WA5`;
    - audit view: `I-A3`;
    - another tenant's client cache: `I-T1`;
    - the tenant's own cache after a shred: `I-CC12`.
  - IDs follow the dedup policy: `I-K10`.
  - Holding any of `t`'s keys means holding `t`'s authority: `I-T3`.
  - `t`'s keys travel only wrapped by `t`'s keys: `I-K4`.
  - `β` after a shred nobody holds `K_t`: `I-K15`.
- **`I-A3` stays in row A** and is taken by both `clause_N` and
  `clause_A_adm`. D11 lists logs among what `P` observes, so (N) cannot
  hold unless the audit view confines plaintext. That gives `I-A3` a
  second user; it does not change its role.
- **`kiseki_safety` takes no `InF` hypothesis.** The derivation never
  uses one: lemmas ⇒ clauses holds for every execution. The failure model
  enters where the lemmas are discharged (`reference_lemmas`). Without
  `InF` the statement is stronger, and the unused-variable linter would
  reject the hypothesis anyway.

**The two modules Phase 23b left waiting for (N):**

- **`AdvisoryIsolation`: bridged, conditionally**
  (`BridgeAdvisoryIsolation.lean`).
  - `bridge_WA5` proves `I_WA5` from the module's I-WA11 theorems
    (`admitted_request_has_only_admissible_fields`,
    `no_key_material_or_payload_on_channel`). It holds only under
    `TelemetryFromAdmitted`, which says every telemetry artifact is
    built from a request the module admits.
    - That hypothesis reads a *request* filter as governing
      *responses*. It is stated, not derived.
    - It is satisfiable (`wa5_witness` over `refS`). Without it a raw
      payload reaches telemetry (`payload_kept_out_by_admission`).
  - The telemetry conjuncts of `I_K4` and `I_K10` follow the same way.
  - `module_P_iff_one_aux` reduces (P) to a single auxiliary trace for
    the module's data path, using `advisory_failure_never_blocks` and
    `advisory_failure_never_delays`. (P) is still not proved. The module's
    I-WA2 functions ignore health by definition, so this is a fact about
    the model, not about the code.
  - Module theorems the security layer cannot use:
    - I-WA3, I-WA4, I-WA9 and `unverified_owned_ref_rejected`: the
      layer has no authorization, registration or ownership;
    - `advisory_failure_never_reorders`: (P) does not observe order.
  - Recorded departures from the spec rows; none contradicts a row:
    - the module has no plaintext-chunk field;
    - `admitRequest` filters every field, where I-WA11 restricts only
      target fields;
    - I-WA2 names three components, and the module models one health
      value.

- **`KeyEnvelopeSeparation`: bridged, conditionally**
  (`BridgeKeyEnvelopeSeparation.lean`).
  - `bridge_I_K1`, `bridge_I_L7` and `bridge_I_K2` follow from
    `persisted_is_sealed_and_authenticated`,
    `compaction_carries_payload_opaquely`,
    `internal_wire_never_carries_plaintext` and
    `internal_wire_refuses_unauthenticated`. They hold only under two
    hypotheses:
    - `ImagesAt`: device and wire artifacts are exactly the images of
      `persist`, `compact` and internal `admitOnWire`;
    - `KeyOfOwner`: a sealed payload is sealed under its owner's key.
      That is `I-K3`'s content, assumed.
  - `bridge_I_K4` follows from `emitted_log_has_no_key_material`, under
    `Images`, which admits no wrapped key at all. So the bridge does not
    show correct wrapping (`I-K3`, `I-K17`).
  - `bridge_I_T3` follows from the key-group separation, under
    `GroupCustody`. The module's contribution is close to definitional,
    because `mayRead` is equality.
  - `I_K1` and `I_L7` rest on one generic lemma and are not told apart.
  - The module's own I-K4 theorem (`enforcement_is_payload_independent`)
    reads I-K4 as payload-independent authorization. That is not the
    placement lemma, and the bridge does not use it.
  - Non-vacuity: `witness` gives four artifacts over `execW`, and two
    tests show the module's gates bite.
- **The review of this bridge found an ADR-layer defect:**
  `specs/escalations/2026-12-15-tenant-kek-wraps-no-secret.md`.
  - ADR-003 derives every DEK from the system master key alone. The
    tenant KEK wraps only `(epoch, chunk_id)`, which is not secret.
  - That contradicts the Confirmed `I-K3`, `I-K4` and `I-K5`, and both
    lines of (N).
  - Specs win, so neither the theorem nor any invariant changes. The
    lemmas, and `KeyOfOwner`, fail for the design ADR-003 describes, so
    `kiseki_safety` does not cover it.
- With these two bridged, **all 10 remaining protocol modules are
  bridged**, and 4 were retired in Phase 23b. 40 bridge theorems are
  replayed.

**Result.** `kiseki_safety` (`TheoremMain.lean`) derives
T∧O∧D∧R∧I∧N∧A, plus `π_adm`, from 44 lemma hypotheses under symbolic
Ax-C. `reference_satisfies_all` shows some execution in F meets every
hypothesis. (P) is stated (`TheoremProgress.lean`) and not proved. The
theorem's own §8 now separates proven, assumed and stated.

**Gate change.** `theorem-sync` now runs with `--final` in the Makefile
and in `formal-verification.yml`, so a deferred §4 line fails the build.

**Checks run (2026-12-15):**

- `make verify-lean`: exit 0.
  - Anneal 24/24.
  - Audited 120 declarations: 0 `sorryAx`, axioms within {propext,
    Quot.sound}.
  - The nanoda replay passed.
  - The run rewrote the receipts' capture fields only. They were restored
    with `git checkout`.
- The nine Python gates pass:
  - kernel-coverage: 119/145;
  - invariant-attribution: 173 supported / 0 / 0 across 34 rows;
  - unit-source-integrity: 24/24;
  - unbound-steps: 1877, at the ceiling;
  - self-witnessing-steps: 0;
  - adr-impl-refs: OK;
  - adr-mirror: OK;
  - theorem-sync `--final`: 23 of 23 lines, 0 deferred;
  - lemma-index: 44 lemmas, 58 clause uses, 73 refinements.
- `gen_lemmas --check`: 44 lemmas.
- mdbook builds (exit 0).
- Negative tests. Each edit was reverted after it was seen to fail:
  - dropping the (N) line-1 tag fails theorem-sync, and so does dropping
    the `π_adm` tag;
  - `clause_N` without `I_K15` fails lemma-index;
  - moving I-K15 from N to Π fails lemma-index on the role itself, not
    only on the counts;
  - a drifted I-K15 row fails `gen_lemmas --check`.
- Coverage:
  - 156 of 215 invariants are claimed (160 before), and 180 are named;
  - families: 0 full, 20 partial, 2 with no claim (I-TQ, I-DI).
- **Not run:** the Rust targets of `make check`. No Rust changed, and
  nothing under `crates/` was read or edited.

**Left undone, and owed:**

- (P)'s proof, and the 23 progress lemmas as hypotheses.
- Computational soundness of the symbolic reading.
- Enforcement of every lemma.
- The ADR-003 escalation.

## Phase 23d — resolving the ADR-003 escalation in the design layers (2026-12-15, in progress)

**Scope, decided by the owner:**

- Three steps, each with its own PR, merged when green:
  - **architect:** correct ADR-003, ADR-044 and ADR-002;
  - **analyst:** agreement, and the spec updates the ADR change exposes;
  - **Lean:** model and bridge updates.
- **The code change is out of scope.** It is a separate story.
  `specs/escalations/2026-12-15-tenant-kek-wraps-no-secret.md` stays open
  for the implementer.

**Precedence.** The ADRs contradict Confirmed invariants (I-K3, I-K4,
I-K5), so the ADRs are corrected and no new ADR is written
(`roles/architect.md`, "Layer precedence"). ADR-044's convergent
encryption (GH #102) and ADR-003's two motivations (no per-chunk key
storage, no per-chunk key-manager RPC) are constraints on the fix.

**Decision: the default dedup policy for tenant data (owner, 2026-12-15).**

- **The default is per-tenant (keyed) dedup.** Cross-tenant dedup
  becomes an explicit per-tenant opt-in.
- **Why it needed deciding:** `I-K10`, `theorem.md` D12 (b) and `A-K4`
  made cross-tenant dedup the default. ADR-044 required per-tenant dedup
  for all tenant data, because a visible chunk ID `H(p)` is a confirmation
  oracle for any guessed plaintext. The two contradicted each other.
- **Why the analyst could not settle it:** the choice trades
  confidentiality against storage savings.
- **The analyst step amends** `I-K10`, D12 (b) and `A-K4` to match, and
  ADR-044 then agrees with the spec as written.

**Architect step, done in the working tree:**

- **ADR-003 Rev 2.** The DEK derivation takes a tenant-protected object
  secret as a second input:
  - for chunks, a convergent keyed hash of the plaintext;
  - for delta payloads, a CSPRNG value.
- **Where the secret is wrapped.**
  - A chunk's secret is recorded in each referencing tenant's composition,
    not in the chunk envelope. This came from a self-review: a wrapping
    per tenant in the envelope would break ADR-017's no-attribution rule.
  - A delta payload's secret is wrapped in that delta's own envelope.
- **ADR-044 rev 3.** The tenant root replaces the master-key derivation
  of the dedup key, which closes ADR-044's Finding B.
- **ADR-002.** Clarified: "derivation material" must include a secret.
- **Review.** An adversary review of the draft found two blocking
  problems: chunk secrets would be in the clear in ADR-040's composition
  store, and ADR-042's `fetch_dek` cannot work under a single-stage
  derivation. It also found four should-fix items. All are addressed:
  - a two-stage derivation;
  - secrets copied only as opaque wrapped blobs;
  - inline content sealed as a chunk;
  - delta object IDs defined;
  - the KDFs named;
  - the rotation and tenant-root limits stated;
  - ADR-007, -028, -040, -042 and -044 made consistent.

  One older contradiction the review found is recorded in the escalation
  and left open: chunk references outside the encrypted payload (ADR-030)
  versus ADR-017's no-attribution claim.
- **Checks:** adr-mirror OK, adr-impl-refs OK.

**Analyst step (2026-12-15).** `theorem.md` §7 G37 records it.

**G37a: the dedup default.** I-K10, I-X2, I-T1, D7, D12 (b)/(c), A-K3
and A-K4 now say per-tenant dedup is the default and cross-tenant dedup
an opt-in.

**G37b: the key rows.**
- I-K3 states the property, not the mechanism.
- I-K17 binds the object's ID.
- I-K20 re-wraps every tenant-wrapped secret.

**Supporting text.** The glossary gains three terms:
- *System master key*, replacing "system KEK";
- *Object secret*;
- *Tenant root*.

*System DEK*, *Tenant KEK*, *Envelope*, *Crypto-shred* and *Tenant KMS
provider* are updated. The domain model's key entities and F-K4 are
updated too.

**Lemma docstrings.** `gen_lemmas.py` regenerated I_T1 and I_K10. Only the
docstrings changed. The proofs are untouched and compile.

**Checks run:**
- gen_lemmas `--check`: 44.
- lemma-index: OK.
- theorem-sync `--final`: 23/23.
- invariant-attribution: 173 / 0.
- adr-impl-refs: OK.
- adr-mirror: OK.
- Strict Lean compile of TheoremCrypto and TheoremNLemmas: OK.
- Not run: the full `make verify-lean`. CI runs it.

**Owed to the implementer:** three Gherkin step texts still state the old
model. They are listed in the escalation.

**Lean step (2026-12-15).**

**Model.** `TheoremCrypto.lean`:
- adds the object secret `osec t i`;
- adds a key-derivation map `SecExec.derive`;
- closes knowledge under derivation as well as unwrapping (`knowN`);
- renames the dedup flag `optOut` to `keyed`, with the same polarity:
  `true` means per-tenant IDs, now the default.

**Lemma.** `I_K4` gains a derivation half, `DerivesInDomain`: deriving a
key of `t`'s domain needs a key of `t`'s domain, and `K_t` is never
derived.
- The I-K4 row, "without tenant key material", already covers keys
  reached by derivation. So no new lemma was added, the count stays at
  44, and I-K3 stays a refinement.
- `knowN_nodom` and `knowN_noKek` take the derivation hypothesis.

**Reference.** `TheoremNReference.lean`:
- the reference model now derives each DEK from `sys 0` and the
  `K_0`-wrapped object secret;
- its cluster admin holds `sys 0` and lacks `K_0` (`n_witness`).

**Rev 1 counter-model.** `refS1` is the same execution with Rev 1's
derivation.
- `rev1_other_lemmas`: it meets every other (N) lemma.
- `rev1_not_inDomain`: it fails the derivation half.
- `rev1_breaks_N`: (N) fails, because the admin derives tenant 0's DEK
  and reads the payload.

So the derivation half is necessary. This is the escalation's finding,
checked by the kernel.

**Bridges.** `BridgeKeyEnvelopeSeparation` and `BridgeAdvisoryIsolation`
take the derivation half as an explicit hypothesis. Neither module models
key derivation, so this half is assumed, not bridged.
- Making `KeyOfOwner` proven needs a derivation model in the protocol
  module. That is not done; it is owed.

**Constructivity.** Core's `List.all_eq_false` pulled in
`Classical.choice`, through `kiseki_safety`. It was replaced by an
inductive lemma, and the axiom audit is clean.

**Replay list.** Two new entries: 122 in total, 11 for the theorem. The
`^theorem` count is re-measured at 487.

**Correction (2026-12-15): stale storage names.** ADR-003 Rev 2 named
`compositions.redb` and `small/objects.redb`, and its note in ADR-040
sat inside the redb layout sketch. redb has been gone since ADR-022 rev-7
(2026-12-13). Compositions moved to fjall in rev-2 and the small-object
store in rev-5, with the same postcard record, so the design is
unaffected. Only the names were stale.
- The names are now engine-neutral.
- The ADR-040 note moved under its Status line, marked as the reason the
  redb layout is historical.
- **Cause:** ADR-040 and ADR-030 were read as current without checking.
  They still describe redb as current in about 80 places, and ADR-022
  rev-7 does not reach them.

**Decision: tenant-to-chunk attribution (owner, 2026-12-15).
Attribution is declassified explicitly** (`theorem.md` §7 G38).

The question was settled from the spec alone, also by owner decision. The
layers are:
- **specs and Lean state the soll;**
- **code is the ist;**
- **ADRs and docs** may carry ist notes, but only marked ones.

**What the soll says:**
- No invariant protects attribution.
- Single-tenant shards plus the cleartext shard header (`I-K3`) make
  attribution visible by construction.
- D12 kept the execution's structure fixed without saying so.

**Changes:**
- D12 now says that structure is common to `E` and `E'`.
- ADR-017 Rev 2 promises only what the soll does.
- The glossary's *Cluster chunk state* is rewritten as soll. It had been
  reporting ist: phases and gateway messages.
- No Lean change. `EquivT` already varies contents only, so the Lean
  already stated this soll.

**Not done (owed):**
- ADR-026, ADR-030 and ADR-040 still describe redb-era storage as
  current. Their implementation notes need marking as historical, as
  ADR-022 rev-7 did for itself.

## Phase 23e — docs swept to the soll (2026-12-15, in progress)

**Decided by the owner:**

- **Soll pages are rewritten from specs, ADRs and Lean only:**
  `docs/architecture/`, `docs/security/` and the formal pages. No code
  is read.
- **Ist pages get a banner saying they are unverified:** `docs/admin/`,
  `api/`, `guide/`, `operations/` and `performance/`. They are not
  checked against code in this phase.
- **History moves out of the published spec.**
  - `theorem.md` §7's gap log moves to `specs/theorem-gaps.md`, and its
    references are updated.
  - `theorem.md` keeps the soll; its §8 states what is proven, assumed
    and stated.
  - `formal-verification.md` becomes a present-tense description.
  - History stays here and in git.
- **Execution:** parallel by section, through background delegates under
  `roles/delegate.md`. Every diff is reviewed before it lands, with one
  PR per section.

**Moved here from `docs/architecture/formal-verification.md` (Phase 23e):
the defects that spec-first verification found.** This is history, so it
no longer appears in the published page. The text below is verbatim.

### Production defects caught and closed during formal verification

Authoring `Spec.lean` directly from `specs/invariants.md` and Kiseki's ADRs — rather than transcribing existing Rust branches — surfaced five classes of concrete spec-vs-code discrepancies and edge-case defects, all fixed in production `crates/`:

| Subsystem & Governing Spec | Defect Surfaced by Spec-First Verification | Production Resolution |
|---|---|---|
| **Pool capacity headroom** (`I-C5`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md), [ADR-048](../decisions/adr/048-slab-ec-compactor.md)) | `PoolHealth` in `crates/kiseki-chunk/src/device.rs` modeled only 4 states (omitting `ReadOnly`), conflating client placement rejection (`Critical`) with internal compaction/repair cutoff. | Expanded `PoolHealth` to 5 states (`Healthy`, `Warning`, `Critical`, `ReadOnly`, `Full`) with distinct `accepts_client_placements` (`< critical_pct`) and `accepts_internal_writes` (`< readonly_pct`) gates so slab compaction and EC repair retain headroom above `critical_pct`. |
| **64-bit integer overflow at multi-PiB scale** (`I-SF2`, `I-L10`, `I-L11`, `I-L13`) | `total * u64::from(pct) / 100` in `system_disk.rs` overflowed `u64` above `~184 PiB`, and shard-ratio multiplications (`shards * 1000 >= nodes * floor`) could wrap at extreme `u32`/`u64` boundaries. | Replaced raw multiplication-before-division with exact `(bytes / 100) * p + ((bytes % 100) * p) / 100` quotient-remainder decomposition and `u128`-widened ratio comparisons across `inline_budget_kernel.rs`, `shard_topology_kernel.rs`, and `split_merge_kernel.rs`. |
| **SPIFFE URI percent-encoding & SAN uniqueness** (`I-Auth3`, `I-NG4`, [ADR-042](../decisions/adr/042-native-gateway-data-service.md)) | Ad-hoc URI checks risked inconsistent handling of percent-encoded path separators/NUL/control bytes (`%2F`, `%5C`, `%00`), uppercase unreserved percent-encoding evasion, or certificates carrying multiple tenant SANs. | Unified `kiseki-transport::spiffe` and `kiseki-gateway::native::canonical_san` on `spiffe_san_kernel.rs`, enforcing RFC 3986 decoded-byte admission and strict `tenant_san_count == 1` uniqueness. |
| **FUSE cancelled-task slot leak & drop telemetry** (`I-FUSE-2`, `I-FUSE-4`, `I-FUSE-7`, [ADR-043](../decisions/adr/043-system-library-ffi.md)) | `CancelGuard::drop` in `crates/kiseki-fuse/src/bridge.rs` replied `EIO` on task cancellation/panic without calling `release_slot`, permanently leaking an `in_flight` slot and `pending_count`; `BridgedReply::drop` also omitted the `kiseki_fuse_drop_without_consume_total` increment. | Wired `fuse_safety_kernel.rs` (`bridge_outcome_releases_slot`, `reply_drop_action`) into `bridge.rs` and `reply.rs`, guaranteeing `in_flight` slot release on every task exit path (`Normal`, `Panicked`, `Cancelled`) and consistent unconsumed-reply telemetry. |
| **C-FFI raw pointer & slice guards** ([ADR-043](../decisions/adr/043-system-library-ffi.md)) | `kiseki_open` lacked a `seed_addr == NULL` check prior to C-string traversal, `kiseki_write` lacked a `(data == NULL && data_len > 0)` guard before `slice::from_raw_parts`, and `kiseki_read` invoked `copy_nonoverlapping` unconditionally even when `copy_len == 0`. | Routed all 8 `extern "C"` exports in `crates/kiseki-client/src/ffi.rs` through `kiseki_ffi_check_nonnull`, `kiseki_ffi_check_slice_ptr`, and `kiseki_ffi_write_u64_out` in `ffi_kernel.rs`, and guarded `copy_nonoverlapping` on `copy_len > 0`. |

**Write durability is split into two pages (owner, 2026-12-15).** The soll
picture is `docs/architecture/write-durability.md`. It is drawn from
theorem D2–D7, F, (D), (T) and (I), the lemmas that `clause_D` and
`clause_I` take, and the bridges. The operational picture (fsync points,
mounts, kernel layers, measurements) moved to
`docs/operations/write-durability-stack.md` and carries the ist banner.

**Spec questions the docs sweep surfaced.** These are owed to the
analyst and architect. No page invents a soll for them.

1. `domain-model.md` is stale against ADR-003 Rev 2, ADR-047 and G1:
   - §7 says "tenant KEK wraps system DEK";
   - its I-L2, I-X3 and I-V1 summaries predate ADR-047 and G1;
   - its cross-context row reads "Key Management → Chunk Storage: System
     DEKs".
2. `module-graph.md` is stale:
   - it lists binaries that do not exist (`kiseki-gateway-nfs`/`-s3`,
     `kiseki-keyserver`, `kiseki-client-fuse`);
   - it omits `kiseki-chunk-cluster`, `kiseki-fuse`, `kiseki-tracing`
     and `kiseki-backup`;
   - it lists `cxi` and `verbs` as cargo features, against ADR-042
     §2.3–2.4.
3. **Where a native client encrypts.** The domain model §6 and the
   glossary say the native client encrypts, so plaintext never leaves
   the workload. ADR-042 §10 makes server-side decrypt (`ServerOnly`)
   the default for reads. The soll for native writes is not stated.
4. I-CC1 names SHA-256 for the content-address check. That conflicts
   with ADR-044 rev 2 (BLAKE3) and with I-K10 (keyed IDs by default). It
   is also unstated how a `ServerOnly` client verifies a keyed ID.
5. **Ax-C on the cxi and ibverbs links.** Every link that carries tenant
   data must be encrypted:
   - cxi has attestation, but no stated channel encryption;
   - for ibverbs it is unstated whether rdma-cm TLS covers bulk RDMA
     payload.
6. **I-C5** states only the Critical thresholds. The ReadOnly and Full
   thresholds, and the compaction/EC-repair headroom, are in ADR-024
   only.
7. **Base transfer.** I-L4 and `D_truth` require a transferable shard
   base, but ADR-040 §D6.2 is a deferred sketch. No accepted construction
   exists.
8. **G16 is still open.** No lemma states that system key material is
   durable.
9. **ADR-022's Decision section still says "Use redb".**
10. **S3 SigV4** and the mapping from access key to tenant rest only on
    ADR-023 conformance; no invariant states them.
11. **Revocation** is specified only on the native path (I-NG17,
    Proposed). Raft peer authentication has no I-Auth row and rests on
    I-K2 and Ax-C.
12. **NFS.** Kerberos is unspecified, and NFS-to-tenant mapping is only
    implied by I-PN7.
13. **SPIFFE.** I-Auth3 maps SPIFFE IDs to the tenant hierarchy, but
    I-NG21's canonical pattern carries only `org_id`.
14. **FIPS.** A-R1 requires FIPS-validated modules, while ADR-044 rev 2
    makes non-FIPS BLAKE3 the default.
15. **Admin anonymity.** I-A3 and ADR-015 keep admin views
    tenant-anonymous, but G38 declassifies attribution, so anonymity is
    policy above (N), not confidentiality.
16. **I-Auth2's credential format** is unspecified.
17. **ADR-003 and ADR-007 still name `kiseki-keyserver`**, a crate that
    does not exist.

Docs citations the sweep corrected:

- Isolation was called "clause (I)". It is (N).
- I-NG4 was cited for SAN hardening. The right IDs are I-NG1 and I-NG21.
- I-C7 and I-C8 were cited for on-disk CRC. The source is ADR-029.
- I-FUSE-5 was cited for ZeroOnCancel. I-FUSE-5 is the session-thread
  rule.

**Phase 23e is to be finalized across specs, ADRs, Lean and docs (owner,
2026-12-15).**

Owner decisions:

- **Native crypto boundary.** Follow I-K2 and ADR-042 §10. ServerOnly is
  the default. The server seals every write in both modes, because the
  chunk ID and the object secret need the tenant scope key. Plaintext
  crosses only the authenticated client edge. TrustedCompute changes
  reads only. `domain-model.md` §6 is amended to match.
- **RDMA bindings (cxi, ibverbs) carry only ciphertext.** They carry
  tenant data only as sealed envelopes: TrustedCompute reads and
  server-to-server chunk traffic. A ServerOnly plaintext response must
  use an encrypted binding. Ax-C then holds with no new assumption.
- **FIPS is a profile requirement.** A-R1 is amended: a regulated
  deployment must run the FIPS profile. Both profiles satisfy Ax-C, and
  the default stays BLAKE3.
- **Base transfer is settled in ADR-040.** An ADR-040 revision makes
  D6.2 the decision, in engine-neutral terms:
  - a shard snapshot carries the base and its boundary `b`;
  - it is installed atomically;
  - the receiver resumes from `b`.

  The wire format is left to implementation. This closes the spec side
  of the 2026-12-14 pruned-shard escalation; the code stays owed.

Defaults taken without an owner question:

- **Tenant attribution at the client edge.** One new invariant: every
  client-edge request is attributed to exactly one tenant from its
  authenticated credential. That credential is the mTLS SAN for native
  and NFS-over-TLS, and the SigV4 access key for S3. Kerberos is not part
  of the soll.
- **Revocation.** I-Auth1 gains certificate revocation on every mTLS
  listener.
- **SPIFFE.** I-Auth3 is reconciled with I-NG21's canonical pattern.
  I-Auth2's credential format stays the tenant IdP's choice.
- **G16 is closed by a new (D) lemma:** system key material is held to
  the quorum standard and can be restored. It is mechanized in the (D)
  derivation.
- **I-CC1** uses I-K10's chunk-ID function, not SHA-256.
- **I-C5** adopts ADR-024's ReadOnly and Full thresholds.
- **I-A3:** admin anonymity is policy above (N), not confidentiality
  (G38).
- **Stale names in ADRs.** `domain-model.md`, `module-graph.md` and the
  stale ADR text (ADR-022, -026, -030 and -040 on redb; ADR-003 and -007
  on `kiseki-keyserver`) are corrected, and ist notes are marked as
  historical.

**Phase 23e: finalized across specs, ADRs, Lean and docs (2026-12-15).**

- **Specs:**
  - G39a–g are recorded in `theorem-gaps.md`.
  - Invariants: three new (I-K21, I-Auth5, I-NG29) and six amended
    (I-Auth1, I-Auth3, I-CC1, I-C5, I-A3, and A-R1 in `assumptions.md`).
  - `domain-model.md` §6/§7 and `module-graph.md` are aligned with the
    decisions.
  - Ax-C now covers the RDMA bindings.
  - The lemma index holds 218 invariants: 45 lemmas, 75 refinements.
- **ADRs:**
  - ADR-040 rev 3 decides §D6.2.
  - ADR-042 §2 and §10 state that RDMA carries ciphertext only and that
    the server seals every write.
  - ADR-044 records FIPS as a profile requirement.
  - ADR-007's Decision line now says the keyserver derives nothing per
    chunk.
  - ADR-022 rev-1, ADR-026 and ADR-030 mark their redb text as
    historical.
  - Mirrors are synced.
- **Lean:**
  - The model gains a `keys` group, `D_truth` its quorum conjunct, and
    `clause_D` takes `I_K21`.
  - The reference and the BootOrderAndPlacement bridge supply it.
  - No replayed declaration was added or removed.
- **Docs:**
  - The pages touched by each decision are updated: data-flow, overview,
    bounded-contexts, transports, authentication, model, encryption,
    tenant-isolation, client-cache and write-durability.
  - The counts are re-derived in CLAUDE.md, INDEX.md, the
    `verification/README.md` and formal-verification.md: 156 of 218
    claimed, 180 of 218 named, 62 unclaimed.

**Corrections to the sweep's question list:**

- **Item 17 was wrong.** ADR-007 *decides* `kiseki-keyserver` as the
  binary for the dedicated key-manager nodes, so the name is soll and
  stays. Only its stale "derives per-chunk DEKs" line was fixed.

**Still owed:**

- **Architect:**
  - dependency rules in `module-graph.md` for `kiseki-chunk-cluster`,
    `kiseki-tracing` and `kiseki-backup`;
  - redb text inside ADR-040's body (§D5 and the recovery procedure),
    which the Status note marks as historical.
- **Not mechanized:** I-Auth5 and I-NG29 have no protocol-module claim.
- **Implementer:**
  - ADR-003 Rev 2;
  - the ADR-040 §D6.2 base transfer;
  - I-NG29 binding selection;
  - revocation on every mTLS listener;
  - the three Gherkin step texts;
  - the proof of (P).

**The Phase 23e owed list is closed on the non-code side (2026-12-15).**

- `module-graph.md` gives dependency rules for `kiseki-tracing`,
  `kiseki-chunk-cluster` and `kiseki-backup`, derived from ADR-057, -041
  and -016.
- The control-plane firewall now includes `kiseki-tracing`, as ADR-057
  records.
- Every ADR-040 section written for redb carries a marked historical
  engine note. §D6.2 is engine-neutral and exempt.
- `NativeGatewaySemantics` mechanizes `I-NG29`
  (`plaintext_never_on_unencrypted_binding`, with a naive-selector
  counter-model) and `I-Auth5` (`admitted_request_has_exactly_one_tenant`,
  where ambiguous and unknown credentials are refused). Both are added to
  `REPLAY_DECLS`.

New figures:

- `REPLAY_DECLS` has 124 entries: 73 + 11 + 40.
- `^theorem` returns 496.
- Claimed: 158 of 218. Named: 182 of 218. Unclaimed: 60.
- The gate reports 175 claims supported.

Still open, all code or proof:

- the implementer items (ADR-003 Rev 2, the ADR-040 §D6.2 base transfer,
  I-NG29 binding selection, revocation on every mTLS listener, the three
  Gherkin step texts);
- the proof of (P).

## Phase 23f — `I-L1` and `I-L2` bridged from `DecoupledAckRaft` (2026-12-15)

The Phase 23b review dropped both claims: the module had one committed log
and no replicas, and no step acknowledged anything. The owner chose to
extend the module, not to wipe the claims. Lean only; no code read or
changed.

**Model.** The module gains per-replica committed logs, a live set, and
intents that record the replicas each is durable on. Four steps are new:

- `replicate r` installs the next committed entry;
- `ackIntent d q` acknowledges only on a quorum of live replicas with the
  chunks durable;
- `incorporateIntent` moves the oldest intent into the log;
- `crash r` removes a replica only while a quorum stays live (`F2`).

The existing theorems still hold over the new steps.

**Theorems.** All replayed:

- `replica_logs_prefix_comparable` (`I-L1`) — under
  `step_preserves_quorum_invariant`.
- `acked_intent_held_by_live_replica` — quorum intersection acting on
  the state. It is the step-level form of the old static quorum theorem.
- `intent_kept_or_logged` — no step drops an intent except into the log.
- Witness: an ack on `[0, 1]`, a crash of 0, then the intent is
  incorporated, and one replica installs it while another lags.
- Counter-model: `ack_below_quorum_is_lost`. An intent durable on one
  replica has no live holder after a crash that `F2` allows.

**Bridge.** Abstract replicas are the replica logs. Abstract intents are
the intents a live replica holds, so `bridge_I_L2` needs the quorum
theorem as well as the bookkeeping. `bridge_I_L1` and `bridge_I_L2` take
`QuorumInv` of the initial state; `witness_meets_bridge_hypotheses`
shows it is satisfiable. `bridge_I_L5` and `bridge_I_CS1_ack` now also
cover intents and intent acks, under the same hypothesis.

**What it does not model.** Leader election and log repair. Replicas
install only committed entries, and that the committed log is append-only
is `I-L3`. Raft's leader-completeness is the reason this abstraction is
sound; it is assumed here, not proved.

**Figures.**

- `REPLAY_DECLS` has 133 entries: 79 + 11 + 43.
- `^theorem` returns 515.
- Claimed: 160 of 218. Named: 182. Unclaimed: 58.
- The gate reports 177 claims supported.

## Phase 24 — pull code and tests to the theorem (opened 2026-12-15)

Phase 23 mechanized the theorem. `kiseki_safety` derives the safety clauses
from **45 safety lemmas**, and `reference_satisfies_all` shows they can all
hold together. Whether the shipped code meets each lemma is not proven by
any of that.

Measured at the start of the phase:

- 18 of the 45 are claimed by an Anneal unit row.
- 16 are named, in prose only, by some feature file. No scenario tag
  carries an invariant ID.
- **20 have neither.** They include `I-K1`, `I-K2`, `I-K4`, `I-L3`,
  `I-CS1`, `I-X3`, `I-V2` and `I-T3`.

There are three more gaps. No Anneal spec is shown to imply the lemma it
claims. Kernel coverage counts *a reference from production*, not *the
decision at the enforcement point*. And Tier 2 is red on `main`.

The owner decided (2026-12-15) that Phase 24 runs steps 0–6 below, with
code back in scope. The no-code rule held through Phase 23 only.

### Fixed rules

1. **The unit of work is the safety lemma**, not the crate or the feature
   file. The 45 IDs come from `theorem.md` §5 (`lemma-index.py`). Each ρ
   refinement belongs to the lemma it refines.
2. **Specs are ground truth.** When code disagrees with a lemma, the code
   is wrong. If the lemma itself looks wrong, the spec route of Phase 23
   applies: a G-entry in `theorem-gaps.md`, a spec fix, and an escalation
   when two Confirmed invariants conflict. Never weaken a Lean statement or
   a test to make something pass.
3. **A verdict is never reasoned, only run.** A row reaches ENFORCED only
   when every evidence column below has been executed and its result is
   recorded.
4. **Bugfix protocol.** First a red test (a BDD scenario that asserts an
   observable artifact, or a `scenario_<context>_<behavior>` unit test),
   then the fix, then green. No `TODO`/`FIXME` is left behind.
5. **Tests are deleted only with a record.** Step 5 lists each one, with
   the proof that makes it redundant.
6. **Commits.** `make` before every commit, plus `make verify-lean` when
   `*_kernel.rs`, C-FFI entrypoints or `verification/` change. Lean-only
   commits carry no Claude footer; everything else does. Builds use
   `TMPDIR=$PWD/target/test-tmp`, never `/tmp`. Never stage the owner's
   uncommitted `store.rs` / `runtime.rs` edits or the untracked profile
   files.
7. **Pacing.** Re-read this section and the latest step record every one
   or two actions, and record each decision in the turn it is taken.
   Delegates work under `roles/delegate.md`, and every delegated diff is
   reviewed before it lands.
8. **The only stop** is rule 2's conflict between two Confirmed
   invariants. Every other finding is fixed in the phase or recorded with
   an issue.

### Step 0 — a test base that can gate

- **GH #99.** On 2026-12-13 the scenario failed 3 of 3 runs on `main`,
  but the issue is closed. The apply hook registers each new shard's Raft
  group on every node, and the assigned leader never calls
  `initialize_membership`. First reproduce it red on this branch, then
  fix it: rendezvous on "all replicas registered", then the assigned
  leader initializes. Finally reopen #99 or file a new issue, so the
  tracker matches the suite.
- **Rotating failures.** Run `make test-slow` three times and record each
  failure.
  - A failure that reproduces is a bug, and gets rule 4.
  - A failure that is environmental gets a root cause, or `@flaky` with
    an issue. Never a silent retry.
- **Tier 3.** Run `make e2e` once and record the result per test. It has
  not run since 2026-05-05.
- **Exit:** three consecutive green `make test-slow` runs on the branch,
  and the Tier 3 result recorded.

### Step 1 — the obligation table

`specs/architecture/enforcement-map.md` is the slot, so this step does not
create a new file. It gains a machine-parsed section with one row per
safety lemma:

| lemma | clause | ρ | enforcement point (`path::symbol`) | Anneal unit | kernel ⇒ lemma bridge | caller evidence | scenario tags | mutant | verdict |

- **Verdicts:**
  - `UNBUILT`: no enforcement point exists; the row names an issue.
  - `PROVEN-ONLY`: a kernel is verified, but the decision is not made by
    it.
  - `WIRED`: the kernel decides at the point; the mutant has not run yet.
  - `ENFORCED`: every column is filled and the mutant was killed.
- **Gate:** a new `verification/lemma-obligations.py`, added to
  `make verify`, checks:
  - every safety lemma has exactly one row;
  - every named symbol and file exists;
  - every named unit exists;
  - every tag occurs in some scenario;
  - no verdict is above what its columns support.

  A row whose evidence cannot be located fails. It does not pass.
- The old family rows stay as design intent, under their existing banner.

### Step 2 — kernel ⇒ lemma bridges (Lean only)

For each lemma that an Anneal unit claims, add a Lean bridge from the
unit's `Spec.lean` statement to the lemma's per-step form. This is the
Phase 23b technique: a map, plus a theorem proven from the unit's own
spec.

- A unit whose spec is weaker than the lemma is a finding. Its claim is
  narrowed, or its spec is strengthened and the kernel re-proven.
- The bridges are added to `REPLAY_DECLS` and to the umbrella. Every
  count is re-derived.

### Step 3 — caller binding (reads code)

For each row, read the enforcement point and show that the verified kernel
makes the decision there: on the shipped path, with its result used.

- A wrapper nothing calls is not enforcement. Neither is a kernel called
  only from tests.
- Where the decision is re-implemented beside the kernel, wire the kernel
  in under rule 4.
- `kernel-coverage.py` gains a per-lemma mode that checks the row's
  enforcement-point symbol, not "any reference from production".

### Step 4 — BDD ↔ lemma

- Tag the scenarios that falsify a lemma `@lemma:I-xx`, and those that
  falsify a refinement `@rho:I-yy`.
- **Gate:** every safety lemma has at least one tagged scenario that:
  - runs in Tier 2 (not `@deferred-feature`, not `@e2e-deferred`);
  - is not self-witnessing.

  This lands as an extension of `unbound-steps.py`.
- **Mutants.** Each lemma gets one recorded patch in
  `verification/mutants/<lemma>.patch` that disables its enforcement
  point. A slow-tier script applies it, runs the tagged scenarios, expects
  at least one to fail, and reverts. A mutant that survives means the
  scenario cannot fail, and the row stays below ENFORCED.
- **Pruning.** The 1,877 unreachable step definitions are removed, and the
  `unbound-steps` ceiling ratchets down with them.

### Step 5 — prune tests the proofs replace

A unit test that only checks examples of a pure kernel, which Anneal
proves for all inputs, is deleted or kept as a single smoke test.

- Each deletion is listed here with the unit and spec clause that covers
  it.
- Tests of wiring, composition, crash, concurrency or performance are not
  touched.

### Step 6 — fix what steps 0–4 find

The work is done lemma by lemma, under rule 4. It includes the open
implementer items:

- ADR-003 Rev 2 key derivation (`I-K4`): #332, **done** (2026-12-16);
- the ADR-040 §D6.2 base transfer: #370 (with #223, #220), plus an
  architect decision on pruning until it exists;
- the ADR-040 transient-skip amendment (G35c, I-CP6): #368, architect;
- `I-NG29` binding selection: #369;
- revocation on every mTLS listener (`I-Auth1`): #339;
- GH #358, nodes take a rotated system master key without a restart
  (`I-K6`); after #332 phase 6. Added by owner decision 2026-12-16.
  **Done except its multi-node tests** (2026-12-16);
- the three Gherkin step texts owed from Phase 23e: **done** in
  `1da5cf25` (re-checked 2026-12-16: the old texts occur nowhere in
  `specs/features/`);
- the code side of the open escalations.

Each item now names its issue (2026-12-16, owner request). Found during
step 6 and filed: #363, #364, #365, #366, #367.

Each fix moves its row's verdict up, and only on evidence that was run.

### Step 7 — capture the final state machines in specs and docs

**Decided (owner, 2026-12-16).** Once the plan has landed the state
machines are final, and each must then be captured in `specs/` (soll)
and represented in `docs/`. It runs last because steps 0–6 still change
them: #338 and #342 refused merge and drain, and #109 adds key-manager
readiness.

Slots, so no new file is created where one exists:

- **specs:** `specs/architecture/data-models/*.rs` already declares some
  lifecycle enums (`ShardState` in `log.rs`, `DeviceState` in
  `chunk.rs`, `AdvisoryState` in `advisory.rs`). Each machine gets its
  states and its allowed transitions there, with the invariant or ADR
  that owns each transition. The Raft groups' command sets go in
  `api-contracts.md` next to their context's interface.
- **docs:** `docs/architecture/raft.md` for the Raft groups and the
  shard lifecycle, and the operator page for each lifecycle a user can
  drive (`docs/admin/cluster-management.md` for nodes, devices,
  shards).

Inventory, from a name-only check on 2026-12-16 (states compared by
name, transitions not yet read). Re-derive it when the step starts:

- **Raft state machines (4 in code):** shard log (`LogCommand`, 11
  commands; `IncorporateIntent(s)` named in no doc), key manager
  (`KeyCommand`: 3, none named in a doc), audit (`AuditCommand`: 2,
  none named), cluster control (`ControlCommand`: 7, named almost only
  in ADR-049). `raft.md` lists a fifth group, the internal tenant KEK
  store (ADR-028, I-K19), which has no Raft state machine in code.
- **Lifecycle enums:** `NodeState` and `DeviceState` match ADR-035 and
  ADR-050 state for state. `ShardState` (7 states) is complete in no
  doc; `raft.md`'s lifecycle table lists events, not states.
  `ViewState`, `CircuitState`, `OptOutState`/`AdvisoryState` are named
  but their states are not. `NamespaceCreationState`, `MultipartState`,
  `RepairState` and `KeyManagerStatus` are named in no doc.

Done when every state machine in code has its states and transitions in
`specs/`, each transition matched against the code by reading it (not by
name), and a `docs/` page that represents it. A machine in specs with no
code, or in code with no spec, is an escalation, never a silent edit.

### Order and exit

**Order:** step 0, then step 1, then steps 2–4 in lemma batches, with
steps 5 and 6 interleaved.

**Order from 2026-12-15 (owner).** The named priorities (crypto, then the
log) are done. Next, in this order:
1. Steps 3–4 on the 11 PROVEN-ONLY rows, two or three at a time, with
   step 5 per kernel. These are the only rows that can become
   proof-backed. A kernel found off the shipped path is fixed under rule 4.
2. The split fix (escalation decided: option 1), then step 0's three
   Tier 2 runs and one Tier 3 run.
3. The remaining UNCHECKED rows, to WIRED or UNBUILT.

Not now: the POSIX half of `I-CS1`, and a model change that counts
replicas.

- **Priority:** the 20 lemmas with no evidence come first. Within them,
  crypto (`I-K1`, `I-K2`, `I-K4`), then the log (`I-L3`, `I-CS1`), then the
  rest.
- **Then:** the 18 Anneal-claimed lemmas.
- **Last:** the progress lemmas, which wait for (P).

**Exit** (amended 2026-12-15 by the owner; the superseded first line
was "Every safety lemma row is ENFORCED, or UNBUILT with an open issue
and escalation"):

- Every safety lemma row is one of:
  - **ENFORCED**, where a kernel decides the rule. Only these rows are
    *proof-backed*: an Anneal unit verifies the shipped function's MIR, a
    bridge proves the lemma from that unit's spec, and step 3 shows the
    function makes the decision on the shipped path.
  - **WIRED with a killed mutant**, where no kernel can decide the rule.
    These rows are *tested* against the lemma, not proven, and every
    summary says so. A row may stop here only if its notes say why a unit
    would add no proof; a unit whose bridge only restates its hypothesis
    (as for `I-CS1` and `I-L5`) is that reason.
  - **UNBUILT** with an open issue and escalation.
    (2026-12-15: one escalation file per issue suffices; it must name every
    row it covers.)
- Tier 2 is green, and its gates run in CI.
- `lemma-obligations` is in `make verify`.
- The step 5 list is recorded.
- Step 7: every final state machine is captured in `specs/` and
  represented in `docs/` (owner, 2026-12-16).

### Step 0 record

- **GH #99, isolated (2026-12-15, branch `parity/phase-24`).** The
  scenario (`multi-node-raft.feature:608`, filtered with
  `KISEKI_SCENARIO_FILTER`) **passes 3 of 3 runs on its own**. On
  2026-12-13 it failed 3 of 3 inside the full suite. Since then no line on
  the initialization path has changed. `fcfe25a3` (#320) fixed a barging
  lock in `raft_shard_store.rs`, which could plausibly change election
  timing under load. So the isolated pass does not show that #99 is gone.
  The three full `make test-slow` runs decide it.
- **The code path, as read.** `ShardStoreApplyHook::spawn_initialize_as_leader`
  (`cluster_control/store.rs`, GH #101) retries `initialize_shard_async`
  for 15 s, but only while it *errors*. An `initialize` that succeeds
  before the peers have registered their local group relies on openraft's
  election retries to converge. That is a candidate mechanism under load,
  not a finding.
- **Tier 2 run 1 (2026-12-15, branch `parity/phase-24` at `721ea538` plus
  the uncommitted Step 1 files; no product code changed).** The unit tiers
  all passed: 2,736 + 119 fast, 16 + 3 slow. BDD: **370 passed, 2
  failed** of 372.
  - **GH #99 fails under load: 4 of 4 full-suite runs now, 0 of 3
    isolated runs.** Again "2 of 6 shards never elected a raft leader".
    With 3 nodes the 6 shards are assigned 2 per node, so this looks like
    *one node* that never initializes either of its shards. The admin
    create already waits 30 s for leaders and the step waits another 20
    s, so the shards are leaderless for about 50 s; this is not a slow
    election. Two leads remain open:
    - (a) the node never ran, e.g. a port still held by an earlier
      scenario's process;
    - (b) its `initialize` errored for 15 s, which it would log at warn.

    The next step is a diagnostic run with `KISEKI_HARNESS_LOG_DIR`.
  - **Ruled out for #99, but real: control-plane snapshot install never
    creates per-shard groups.** `ControlStateMachine::install_snapshot`
    dispatches `on_namespace_applied` but deliberately skips
    `on_create_namespace`, as its own comment says. So a node that catches
    up through a snapshot has no local Raft group for any namespace
    created before the snapshot, and as an assigned leader it never
    initializes one. It cannot be #99 here: the threshold is 4,000 log
    entries (`kiseki-raft/src/config.rs`) and the harness does not lower
    it. Owed as its own issue.
  - **"Split boundary is the 256-bit midpoint" (`multi-node-raft.feature:554`)
    failed again: 2 of 4 full-suite runs.** The new right shard reported
    the correct start, while the source still reported its pre-split end.
    *My first reading (a follower's stale read) was wrong, and run 2 showed
    it.* See below.
- **Tier 2 run 2 (2026-12-15, `1da5cf25`, node logs on).**
  - BDD: **371 passed, 2 failed** of 373. GH #99 **passed** this time;
    its record so far is 4 failures in 5 full-suite runs and 0 failures in
    3 isolated runs.
  - New failure: "Given a 20-node kiseki cluster". node-10's admin
    endpoint never became ready within 60 s.
    - Its log shows three `Address already in use` errors, all logged as
      non-fatal, on ports the server *derives* from its allocated ones:
      the advisory stream server, the TCP-framed fabric listener on
      `data_port + 50`, and the TCP-framed native binding.
    - So the harness's `KISEKI_FABRIC_TRANSPORT=grpc` pin does not stop
      the `+50` bind. The issue is #161; the harness comment had cited a
      nonexistent #350 and now cites #161.
    - Not established: why node-10 then stopped logging without becoming
      ready. Collision is a lead, not the cause.
- **Tier 2 run 3 (2026-12-15, `05af7f7e`, node logs on).**
  - Unit tiers all passed. BDD: **374 passed, 1 failed** of 375.
  - **GH #99 passed again.** Its record is now 4 failures in 6 full-suite
    runs; the last two passed. The split fix did not touch its path. The
    multi-node cluster is one singleton shared by every `@multi-node`
    scenario (`acquire_cluster`), so state left by earlier scenarios fits
    better than load. Not settled; it needs more runs.
  - **The split scenario passed.** That says only that the control-plane
    leader also led the source shard this time. The escalation stands.
  - **The 20-node start failed again at node-10: 2 of 3 runs, the same
    node each time.** `/health` is a constant "OK" (`metrics.rs:1005`),
    so readiness means only that node-10's metrics listener answers, and
    it never did. Its log looks like a normal boot at this log level.
    - The port map, rebuilt from the run's node logs, puts node-4's
      `data_port + 50` on node-10's *raft* port, 31010, not its metrics
      port. Node-10 still bound raft, because the harness held its reserved
      ports until spawn. So these collisions cost the *earlier* node a
      derived listener; they do not explain node-10.
    - No cluster-size cap exists in the code.
    - **Passes alone: 2 of 2** (`KISEKI_SCENARIO_FILTER`). Like #99, it
      depends on the rest of the suite.
    - **Hypothesis, not checked:** the reservation window. The harness
      releases each port reservation just before spawning
      (`cluster_harness.rs`, `PortReservation::release`), while other
      scenarios run concurrently and other singleton clusters stay alive.
      An ephemeral bind or connect elsewhere can take the released metrics
      port before node-10 binds it.
    - **Against that hypothesis:** a failed metrics bind would log
      `ERROR metrics server error` (`runtime.rs:2794`), which `warn`
      level keeps, and node-10 logged none. Boot also got past the metrics
      spawn to the data-path listener. So the listener most likely bound,
      and `/health` still went unanswered for 60 s. A starved runtime fits
      better than a stolen port.
    - **Not root-caused.** Next: a full-suite run with node logs at
      `info` for `kiseki_server`, plus a thread dump of node-10 when
      `/health` times out.
- **Step 0 exit not met.** Three consecutive green runs need: the split
  escalation decided, the 20-node start root-caused, and #99 settled.
  Tier 3 (`make e2e`) has not run.
  - The midpoint scenario failed again, *with* the 10 s convergence wait
    added after run 1. node-2's log names the cause:

        set_shard_range_blocking: Raft write failed error=leader unavailable: ShardId(…0001)

  - **Root cause (read and run): SplitShard reports success after the
    split's per-shard writes fail.**
    - SplitShard is forwarded to the *control-plane* leader. There,
      `RaftShardStore::split_shard` makes Raft writes on the *source
      shard's* group (state, range) and the new shard's group.
    - The node that serves SplitShard leads those groups only by chance.
      In isolation node-1 leads everything, which is why the scenario
      passes there. Later in the suite, control-plane leadership has
      moved.
    - `set_shard_range_blocking` and `set_shard_state_blocking` log a
      failed write and return `Ok` (their doc comment says so). The split
      therefore returns success while the source keeps its full range,
      overlapping the new shard.
  - **Why it matters: ADR-033 §5a.** The shard's own range is the
    ADV-033-3 enforcement point. AppendDelta must reject a key outside it
    with `KeyOutOfRange`, which is what makes pull-on-cache-miss safe. A
    source that keeps its full range accepts upper-half writes from stale
    caches, silently misplacing them.
  - **Correction.** Run 1's record said no spec needs the per-shard range
    to be fresh, because I-L15 makes the control-plane map the authority.
    That was wrong: §5a makes the per-shard range authoritative for
    admission. The poll added to the step stays, as harmless apply-lag
    tolerance, but it fixes nothing.

### Step 1 record

- **The table is in place.** `enforcement-map.md` has a
  `lemma-obligations` section with one row per safety lemma, 45 in all.
  The gate `verification/lemma-obligations.py` is in `make verify` and in
  CI's "Proof Claims Match The Specs" job. Starting state: **45
  UNCHECKED**.
- **Negative tests, each reverted after it failed.** Each of these exits 1
  with the expected message:
  - deleting a row;
  - an ENFORCED verdict with no evidence;
  - an Anneal unit whose README row does not claim the lemma.
- **Two amendments to the plan above.**
  1. A fifth verdict, `UNCHECKED`, is the default. It sits below UNBUILT.
     Rule 3 forbids starting a row at a verdict nobody has run.
  2. Scenario tags are computed from `@lemma:<ID>` and not typed into the
     table, and the ρ column is dropped, since section 5 is its source. A
     typed copy of either would be a second source of truth.
- **A correction to the phase's opening figure.** "18 of 45 claimed by an
  Anneal unit" came from a line scan that missed range-expanded claims.
  The gate reads rows with `invariant-attribution.py`'s own parser and
  finds **24 of 45**. The figure of 20 with neither a unit nor a feature
  mention is stale for the same reason. It is not re-derived here, because
  the table now carries the per-lemma truth.

### Steps 3–4 record: `I-K1` (first lemma, sets the pattern)

- **Enforcement point, as read.** Every chunk persistence path takes an
  `Envelope` (`ChunkOps::write_chunk`, `write_fragment`; the cluster
  store). `Envelope`'s fields are all `pub`, though
  (`crates/kiseki-crypto/src/envelope.rs:22`), so the type does not
  enforce anything. There are about a dozen non-test literal
  constructions. Most reassemble ciphertext that is already stored, and
  nothing proves which ones do. The gateway seals at
  `mem_gateway.rs:1245` (multipart part) and `:2939` (write) with
  `seal_envelope`.
- **The falsifier, added.**
  - Scenario: `key-management.feature`, "No plaintext reaches a device
    (I-K1)", tagged `@integration @lemma:I-K1`. Through S3 it PUTs a
    32-byte inline object and a 4 MiB chunk object, each carrying a
    marker; every 64-byte block differs, so dedup cannot shrink it. It
    then stops the server gracefully and streams every file under its
    data dir looking for the marker. It also requires the data dir to
    hold at least 4 MiB, so an empty dir cannot pass.
  - Harness: `ServerHarness::data_dir()` and `ServerHarness::stop()`
    (SIGTERM, 5 s, then SIGKILL).
- **The mutant.** `verification/mutants/I-K1.patch` makes `seal_envelope`
  store the plaintext. Writes still succeed, so only the scan can catch
  it.
- **The runner.** `verification/run-mutant.sh <ID>` applies the patch,
  rebuilds, and runs exactly the `@lemma:<ID>` scenarios, using the new
  `KISEKI_TAG_FILTER` in `acceptance.rs`. It reports:
  - KILLED only if a tagged scenario ran and failed;
  - ERROR when the build failed or no scenario ran;
  - SURVIVED otherwise.

  It reverts the patch and rebuilds on every exit.
- **Not yet run.** The scenario's green run and the mutant run wait for
  Tier 2 run 1 to finish, because rebuilding the server would replace the
  binary under the running suite. I-K1 stays UNCHECKED until both are
  recorded.
- **Run (2026-12-15).**
  - The scenario passes on the code.
  - `run-mutant.sh I-K1` reports **KILLED**: the scan found the marker
    in `chunks/data.dev`.
  - The patch was reverted and the server rebuilt.
  - The row is **WIRED**, with enforcement point `seal_envelope` and
    caller evidence `mem_gateway.rs:2939` and `:1245`.
- **Amendment 3 to the plan (the gate was weaker than the plan).** The
  plan defines ENFORCED as "every column is filled". The gate as built
  accepted WIRED's evidence plus a scenario and a killed mutant, with no
  Anneal unit and no bridge; it would have passed I-K1 at ENFORCED. The
  gate now requires both, and a negative test (I-K1 set to ENFORCED)
  exits 1, naming them.

  The plan's WIRED wording, "the kernel decides at the point", is amended
  to "an enforcement point with caller evidence". As written it gave no
  verdict to a lemma enforced at a call site with no verified kernel, and
  I-K1 is one.
- **What ENFORCED needs for I-K1:** an Anneal unit and a kernel ⇒ lemma
  bridge, which do not exist. Making `Envelope`'s fields private is not
  that route.
  - The fields are all `pub`. There are about 20 non-test literal
    constructions across 4 crates and about 230 field accesses.
  - A private-field type would still need a constructor from stored or
    wire parts, so it narrows the door without closing it.
  - It stays a candidate for when a unit is designed, not a step on its
    own.
- **Not falsified: slab tiering.**
  `kiseki-chunk-cluster/src/slab_store.rs::synthetic_envelope` wraps a
  serialized slab as `ciphertext`, with a zero tag and nonce. Its comment
  says the chunks inside are already sealed. No scenario writes through
  ADR-048 slab tiering and scans the device.
- **Fixed in `1da5cf25`: the three Gherkin step texts owed from Phase 23e**
  (step 6's list), plus a fourth found on the way. Steps rebound;
  `unbound-steps` still at its ceiling. Were:
  - `key-management.feature`'s Background still reads "system KEK …
    wrapping system DEKs" (ADR-003 Rev 1).
  - A `chunk-storage` Background reads "cross-tenant dedup enabled
    (default)", where per-tenant dedup is the default since G37.

### Steps 3–4 record: `I-K2`, `I-L3`, `I-K4` (2026-12-15)

- **`I-K2`: WIRED, mutant KILLED.**
  - The harness gained `WireTap`, a recording TCP forwarder.
    `ClusterHarness::start_tapped` points `KISEKI_RAFT_PEERS`,
    `KISEKI_FABRIC_PEERS` and `KISEKI_PEER_DATA_ADDRS` at it, while each
    node binds its real ports.
  - It runs as a dedicated 3-node singleton with plaintext transport.
    Under mTLS the tap would see TLS records, and a plaintext mutant would
    survive.
  - Scenario: the I-K1 marker objects are written to node-1. No forwarded
    byte may contain the marker, and at least 4 MiB must have crossed, so
    a tap that saw no replication cannot pass.
  - Green on the code. `I-K2.patch` (the seal stores plaintext) is
    KILLED: "the marker was on the wire".
  - Not observed: in-process hops, which have no wire.
- **`I-L3`: WIRED, mutant KILLED, after two failed attempts.** Both
  failures are recorded because each one taught something.
  1. *First attempt, single-node:* the mutant **survived**. The cause was
     read, not guessed: with no Raft peers the server uses
     `PersistentShardStore`, and the mutant patched the Raft
     `state_machine.rs`. The scenario and the mutant were on different
     stores, so the survival said nothing about either.
  2. *Moved to the shared 3-node cluster:* the recording step then found
     **no** delta. ADR-047's decoupled ack had acknowledged the S3 PUT on
     the intent, and the delta landed only when the committer incorporated
     it. A bounded wait for incorporation fixed that.

  The scenario then passed on the code, and the strengthened mutant (the
  Raft apply rewrites the previous delta's `hashed_key` and ciphertext)
  is KILLED: "committed delta 1 changed after later writes". The first
  mutant, which rewrote `chunk_refs` and `payload_size`, was dropped; it
  was not shown to bite on any store. The single-node
  `PersistentShardStore` path stays uncovered.
- **`I-K4`: UNBUILT, #332.** ADR-003 Rev 2's derivation is not built. The
  escalation's status now cites #332, and its stale "analyst owed" line is
  corrected.
- **Lead, read and not run: LogService has no per-tenant admission.**
  - `LogServiceServer` is mounted on the data port with no interceptor
    (`runtime.rs:3287`, `:3487`). `kiseki_log::grpc::auth_interceptor` is
    a pass-through TODO.
  - ClusterChunkService gets the SAN-role interceptor under mTLS; LogService
    does not.
  - As read, any certificate the cluster CA signed, a tenant's included,
    could call `AppendDelta` or `ReadDeltas` on any shard.
  - Owed: falsify it on the mTLS cluster before calling it a finding
    (I-T1, I-Auth4).

### Step 2 record: `inplace_view_pin_kernel` (first kernel bridge, 2026-12-15)

**Mechanism, decided here.** A theorem module cannot import an Anneal
unit's `Spec.lean`: Anneal builds it in its own environment (`prelude`,
`Trusted.MirSemantics`). The bridge therefore restates the unit's
`Satisfies*` predicates, each under a `-- kernel-bridge-sync: <unit>
<Name>` marker.
- The new gate `verification/kernel-bridge-sync.py` (Makefile `check:`,
  CI "Proof Claims" job) fails on any copy that differs from its source,
  and on a marker whose unit or definition it cannot find.
- Negative test: changing one `<` to `≤` in the copy failed the gate. The
  copy was then restored.
- What this chain shows: Anneal proves the Rust body meets the predicate;
  the bridge proves the predicate supports the lemma. It does not show a
  caller. That is step 3.

**`theorem/BridgeViewPinKernel.lean`.** The unit's README row claimed
`I-V1`–`I-V4`, `I-CS2`, `I-K9` and `I-L4`. Each claim was checked against
the lemma's statement in `TheoremLemmas.lean`:

| Lemma | Outcome | Why |
|---|---|---|
| `I-V4` | **Bridged, conditional** (`bridge_I_V4`) | `is_pin_expired` is exactly the model's pin liveness under `expiry = acquired + ttl + 1`, with no off-by-one (`unexpired_iff_live`). A `≤` kernel would disagree at the boundary (`off_by_one_kernel_disagrees`). Hypothesis: GC drops a chunk only when no current prefix references it and the kernel calls every referencing pin expired. |
| `I-CS2` | **Bridged, conditional** (`bridge_I_CS2`) | From `I_L3` (log length monotone, `log_length_mono`) and the hypothesis that an object read is served by a view caught up to its log at an instant the staleness kernel accepts. Steps stand for the kernel's clock. That is an assumption of the abstraction. |
| `I-V2` | **Narrowed, claim dropped** | `next_view_watermark` keeps `w` monotone and within the log (`watermark_within_log`). `I_V2`'s content half is not the kernel's. `I-V2` stays claimed by `HydratorCompactionGap`. |
| `I-V1` | **Dropped** | `I_V1` is "watermark ≥ the shard's GC boundary". The view state machine never mentions the boundary. |
| `I-V3` | **Dropped** | `I_V3` is POSIX read-your-writes. The function the claim cited is the staleness bound, which is `I-CS2`'s. |
| `I-K9`, `I-L4` | Not examined | Not safety lemmas of (T)–(A) in this batch; left for a later pass. |

- Strict compile passed (`-DwarningAsError=true`). `#print axioms`: all 9
  declarations ⊆ {`propext`, `Quot.sound`}.
- `bridge_I_V4` and `bridge_I_CS2` were added to `REPLAY_DECLS` and the
  umbrella.
- Obligation rows: `I-V4` and `I-CS2` went to PROVEN-ONLY. `I-V1`,
  `I-V2` and `I-V3` lost the unit from their Anneal column, and each row
  says why.
- The first run of `lemma-obligations.py` after the README trim failed
  on exactly those three rows. The gate bit as designed.

**Figures after the view-pin bridge alone** (superseded below):
`REPLAY_DECLS` 135; 30 theorem modules; 158 claimed; gate 174.

**`theorem/BridgeAuditPolicyKernel.lean` (second unit).** The unit
claimed `I-A1`..`I-A5`. `I-A4` and `I-A5` are not safety lemmas.

| Lemma | Outcome | Why |
|---|---|---|
| `I-A1` | **One conjunct bridged** (`bridge_I_A1_append_only`) | `I_A1` is append-only ∧ quorum-durable. Through a sequence-keyed store, a write at the kernel's `next_audit_sequence` appends (`write_at_next_appends`), but only below `u64::MAX`. At the maximum the kernel returns the tip itself (`saturation_reuses_tip`), so a write keyed by it would replace the last record. Durability is not the kernel's. |
| `I-A2` | **Bridged, conditional** (`bridge_I_A2`) | Given the export is the filter the kernel decides, with every record carrying a tenant. An injective tenant encoding also gives no cross-tenant record (`export_no_cross_tenant`), which `I_A2` does not state. |
| `I-A3` | **Dropped** | `I_A3` is plaintext confinement of audit artifacts (`TheoremNLemmas.lean`). The kernel decides which events the admin view shows, by tenancy, not by content. |

- **Finding, G40c.** `I-A2`'s row says the export carries the tenant's
  events "+ relevant system events". The kernel drops every tenantless
  event (`hasTenant = false → inc = false`). `I_A2` states only
  completeness for the tenant's own records, so neither Lean nor the kernel
  covers the row's second half, and "relevant" is defined nowhere.
  Recorded in `specs/theorem-gaps.md` as open, for the analyst.
- **A gate trap, caught.** The first README edit named the dropped ID
  inside the claims cell's note. The attribution gate reads every ID in
  that cell, so the claim was still counted. The note now names no ID.
- `lemma-obligations` failed on `I-A1` and `I-A2` until the two bridges
  were in `REPLAY_DECLS`. It checks that, as designed.

**`inplace_spiffe_san_kernel` → `I-Auth1`: dropped, no bridge file.**
`I_Auth1` (`TheoremNLemmas.lean`) is confinement of edge artifacts, what
crosses the wire. The kernel's `spiffe_domain_and_path_nonempty` checks
that a SAN's trust domain and path are non-empty. It constrains no term,
so there is nothing for it to support. The unit keeps its `I-Auth3` and
`I-NG*` claims, which are not safety lemmas.

**`inplace_advisory_telemetry_budget_kernel` → `I-WA5`, `I-WA8`.**
- `I-WA5`: the unit is removed from the row's Anneal column, and its README
  claim stays. The k-anonymity floor and fixed response sizes serve the
  row's anti-inference sentences. The symbolic `I_WA5` (plaintext
  confinement) does not model them: D12 declassifies lengths.
  - This sets the rule for the table: the README claim speaks for the row
    text, and the obligation table's Anneal column for the Lean lemma.
  - `BridgeAdvisoryIsolation.bridge_WA5` is a protocol-module bridge. The
    column is defined as kernel ⇒ lemma, so that bridge does not fill it.
- `I-WA8`: **blocked, G40a and G40b** (`specs/theorem-gaps.md`).
  - The kernel implements the row's per-second hint batching (route (b)).
  - Lean's `I_WA8 := Recorded E .advisory` admits route (a) only, and the
    model has no hint class.
  - Lean's `A_recoverable` requires recoverability by the step after the
    event, which no windowed aggregate can meet. The prose of (A) has no
    such bound, and route (b)'s own citation (ADR-057 R2 sampling) needs
    one.
  - Both changes alter a lemma or a clause, so they are the analyst's. No
    bridge is written before them.

**Remaining for step 2 after the first batch:** 14 lemmas across 10 units.

### Step 2 record, second batch (2026-12-15)

**Rule, applied throughout.** The README claims cell speaks for the
invariant's *row text*. The obligation table's Anneal column speaks for the
*Lean lemma*. A unit stays in the column only if a bridge uses its
predicate in a way that removing the predicate breaks. Where a unit serves
the row and not the lemma, the README claim stays and the column entry
goes, with the reason in the row's notes.

| Lemma | Unit | Outcome |
|---|---|---|
| `I-L4` | `log_shard`, `view_pin` | **Bridged, three of five conjuncts** (`BridgeLogShardKernel.bridge_I_L4_retention`): views, live pins and audit. Quorum and a transferable base are not the kernels'. |
| `I-K9` | `tenant_policy` | **Bridged** (`bridge_I_K9`), given a HIPAA read's floor ≥ 2000 ms. `view_pin` leaves the column, keeps the README claim. |
| `I-C2`, `I-C2b` | `tenant_policy` | **Bridged** (`bridge_I_C2`, `bridge_I_C2b`) from the chunk-GC predicate, under `GcByKernel`. |
| `I-T1` | `tenant_policy` | **Bridged** (`bridge_I_T1`): plaintexts admitted by the same-tenant check under an injective id encoding are confined for every other tenant (`allPt_owner_confined`). |
| `I-K15` | `tenant_policy` | **Bridged** (`bridge_I_K15`), given a cached KEK is gone once its TTL has passed since the destroy, and `β ≥ 300` s. |
| `I-C2b` | `key_epoch_dedup` | **Dropped, README too: contradicted.** See below. |
| `I-K15` | `key_epoch_dedup` | **Dropped, README too:** none of its seven functions touches a cache TTL. |
| `I-K10` | `key_epoch_dedup` | **Column only.** `dedup_mode_admissible` serves the row; `IdsOk` is about which ID form a chunk carries. |
| `I-K6` | `key_epoch_dedup` | **Deferred.** `I_K6` is preserved over time. Its content is the cutover rule, which needs a re-wrap progress model before a bridge is more than its hypothesis. |
| `I-L14` | `split_merge` | **Column only.** The tie-break is a strict total order, which serves the row; σ-preservation holds for any order-keeping interleaving of disjoint ranges. |
| `I-L15` | `shard_topology` | **Dropped, README too:** persistence and atomicity, which the kernel never touches. |
| `I-D2` | `crush_placement` | **Dropped, README too:** the row is auditing transitions; the kernel validates them. |

**Findings.**
- **The verified shred-compliance kernel encodes the inverse of ADR-010
  §3.**
  - ADR-010: with a hold, shred proceeds; without one, a compliance
    tenant's shred is blocked unless overridden.
  - `can_shred_with_compliance` blocks a HIPAA shred *while* the hold is in
    place. It has no production caller.
  - The production admin endpoint checks no hold and logs every shred as a
    forced override.
  - New escalation:
    `specs/escalations/2026-12-15-shred-compliance-kernel-inverts-adr-010.md`.
- **The pin rule freezes GC.** `pin_protects_sequence` protects
  `cand ≤ pin_pos`. That is stricter than `I_L4`'s `b' ≤ p.w`, so any live
  pin at or above the base blocks every advance
  (`gc_frozen_by_live_pin`). It is safe for (I). Under a steady stream of
  pins it is a progress concern for (P), not yet escalated.
- **Three bridges first came back non-constructive.** `omega` over `Nat`
  subtraction, and `by_cases` on the undecidable `NoKek`, pulled in
  `Classical.choice`. The per-file `#print axioms` caught them before
  `verify.sh` did. They were rewritten with `Nat` lemmas and a positive
  hypothesis form.
- **A per-module build hides import order.** Each bridge was compiled
  alone into a persistent build directory, where every `.olean` already
  existed. `verify.sh` builds fresh, in `THEOREM_MODULES` order, and
  `BridgeTenantPolicyKernel` sat ahead of `TheoremNLemmas`, which it
  imports. The fresh build failed, and **failed silently**: `lean`'s
  output goes to `axioms.log` in a temporary directory that the exit trap
  deletes, so the run printed nothing but its step header. The module was
  moved after the N-layer bridges. `verify.sh` now prints the log when a
  module fails to compile.

- `I-CC12` (`client_cache`): **bridged** (`BridgeClientCacheKernel.bridge_I_CC12`).
  It uses both the detection bound (≤ the health interval) and the wipe
  decision (wipe iff status destroyed).
- `I-N3` (`node_drain`): **column only.** The caught-up promotion and
  evict checks serve the row's ordering. `I_N3` needs the drain protocol's
  model to carry them, and that model belongs to a protocol bridge
  (`BridgeTopologyDrainAndMerge`, Phase 23b).

**Step 2 stands at:**
- **11 lemmas PROVEN-ONLY on a kernel bridge:** `I-V4`, `I-CS2`, `I-A1`
  (one conjunct), `I-A2`, `I-L4` (three conjuncts), `I-K9`, `I-C2`,
  `I-C2b`, `I-T1`, `I-K15`, `I-CC12`.
- **1 lemma left with a unit and no bridge:** `I-K6` (deferred, needs a
  re-wrap model). `I-WA8` was recorded here as "blocked on G40". G40's
  second pass (`specs/theorem-gaps.md`) showed its kernel decides only
  hint batching, outside the closed E_sec table, so it serves no (A) class.
  The unit was removed from the column, which makes 15 pairs below.
- **14 unit–lemma pairs removed** from the column (15 with `I-WA8`). That count was
  computed from the table's notes; a first draft of this line said 12.
  - Nine of them also lost the README claim: `I-V1`, `I-V2`, `I-V3`,
    `I-A3`, `I-Auth1`, `I-L15`, `I-D2`, plus `key_epoch_dedup`'s
    `I-C2b` and `I-K15`.
  - Six of those invariants are now claimed by no row: `I-V1`, `I-V3`,
    `I-A3`, `I-Auth1`, `I-L15`, `I-D2`.
- **The figures** were re-derived after each batch. The bridge count is in
  `verify.sh`'s `REPLAY_DECLS`.

### Step 2 record: the Anneal → bridge link made a Lean check (2026-12-15)

**The question.** The owner asked whether the Anneal MIR layer was still
right. It was: the full `make verify-lean` passed, with 24/24 units, 144
declarations and the replay. But the link from a unit to a kernel bridge
was weaker than it read.
- A bridge restated the unit's predicate as text.
- Only `kernel-bridge-sync.py`'s byte comparison tied the copy to the
  predicate Anneal proved.

**Decided.**
- `verify.sh` now compiles each unit's `Spec.lean` outside Anneal, against
  Anneal's prebuilt `Trusted` library. This is the same file Anneal proves
  the Rust against in step [2/5].
- It then compiles one generated file per (unit, bridge) pair.
  `kernel-bridge-sync.py --emit-links` writes them, and each states
  `@Spec.<Name> = @<bridge>.<Name> := rfl` for every restated predicate.
- Pairs are separate environments because every unit's module is `Spec`
  and declares `Spec.specs`, so two cannot be imported together.
- The byte comparison stays as `make`'s fast pre-check. Lean's check is the
  binding one.

**Checks.**
- Positive: 15 predicates linked across 5 pairs. `verify.sh
  --protocols-only` passed with 144 audited and the replay passing.
- Negative: in `BridgeClientCacheKernel`'s copy, a conjunct the bridge
  proof does not use was changed from `* 1000` to `* 1001`.
  - The bridge module still compiled.
  - The link step failed and named the pair.
  - The file was restored.
  - Lean reported the failure as a recursion-depth limit while comparing
    the numerals, not a clean mismatch. It is still a failure.
- A same-type, wrong-body definition was also rejected (`Type mismatch`
  on `rfl`) in a hand test.

**What is still not checked by Lean.**
- That a unit's spec is the right rule. The shred-compliance unit is
  verified and inverts ADR-010 §3; see that escalation.
- The bridges' hypotheses about how production calls a kernel. That is
  step 3.
- The receipt binds a spec-manifest digest, not `Spec.lean`'s file hash. The
  link is to the file in the tree, which the same `make verify-lean` run
  re-proves.

**Also corrected:** `formal-verification.md` said the theorem modules have
"51 theorems". `REPLAY_DECLS` has 65 `Kiseki.Theorem.*` entries.

### G40 amendments: route (b) windowed, renewals and hints outside E_sec (2026-12-15)

**Decided on the owner's go-ahead.** The text is in `specs/theorem.md` §4
(A) and `specs/theorem-gaps.md` G40.
- **G40a.** Advisory hint events stay outside E_sec. The advisory row is
  route (a) only.
- **G40d.** Lease renewals leave E_sec. `I_NG23 := Recorded E .lease`,
  and `Cls.leaseRenewal` is removed.
- **G40e**, found while drafting. `I-A7` said "each occurrence", while
  ADR-057 R2 samples `ReplicationBlocked`. The earlier ADR's decision
  stands: `ReplicationBlocked` becomes the one windowed class, and
  `I_A7` gains `WindowedRecorded E .replicationBlocked`.
- **G40b.** Route (b) is owed from `δ_A` after the event, and only for
  windowed classes. A window lost to a crash yields a gap record (route
  (d)'s shape), never for a tenant in backpressure mode.
  - Lean adds `Cls.windowed`, `Cfg.aggWindow` (default 0),
    `Record.windowGap`, `Exec.windowLost` (a window gap counts only
    with a crash step between the event and the check), and an `Exec.due` guard on `A_recoverable` and `A_export`.
  - ADR-057 R2 carries an amendment note, mirrored by `make docs-sync`.
- **G40c** stays open for the analyst.

**What it bought.** `BridgeNativeGatewaySemantics.bridge_I_NG23` held only
for traces with no `RenewLease`. It now holds for every native trace,
because a renewal is no longer an E_sec event.

**What it costs.**
- (A) is weaker for one class. A `ReplicationBlocked` event is owed only
  from `δ_A` after it. Its window can be lost to a crash, provided a gap
  record names the class, tenant and interval, and the tenant is not in
  backpressure mode.
- Every other class is owed at once, as before.
- No witness execution exercises route (b) or the window gap yet. Only
  the derivation carries them.

**Owed to the code (step 3).** ADR-057 R2's aggregator must do two
things: write a gap record for a window open at a crash, and keep
backpressure tenants' windows durable, or record their denials per event.
Neither was checked.

**Checks run for this batch (commit `416c21c1`).**
- `make verify-lean` passed with `BridgeViewPinKernel` registered: 24/24 units, 135 declarations, 0 `sorryAx`, nanoda replay passed.
- `verify.sh --protocols-only` passed with both bridges: 31 theorem modules, 137 declarations, replay passed. Units and Rust were unchanged between the two runs.
- `make` passed: Tier 1 2,737 + 119, 251 smoke scenarios, every gate.
- **Not run:** `mdbook build`, because `mdbook` is not installed here. `theorem.md` changed by one table cell.


### Step 3 record: `I-CS1` (2026-12-15)

**Enforcement point.** `ClusteredChunkStore::quorum_required`, used by the
replication write's gate (`lib.rs:896`). The runtime sets `min_acks` from
`defaults_for(cluster_size)`. The EC path computes its own quorum,
`max(min_acks, fragments needed to read)`, without a cap.

**Defect found and fixed** (`baf8f10a`, red first).
- The replication quorum was `min(min_acks, 1 + peers.len())`.
- The server skips a fabric peer whose channel fails to build, with a
  warning only.
- In a 3-node cluster with both peers skipped, a write was therefore
  acknowledged on one copy.
- The cap was active only in that case. `defaults_for` never sets
  `min_acks` above the copy count, and one node gets `min_acks = 1`.
- A 6-node cluster takes the EC path and was not affected. A claim made
  in conversation that it was is withdrawn.
- One unit test leaned on the cap: `single_node_write_succeeds_with_no_peers`,
  with default `min_acks` 2 and no peers. It now configures
  `defaults_for(1).min_acks`, as the server does.

**Step 4.**
- D-5 is tagged `@lemma:I-CS1`. Baseline: it passes on the real code.
- `verification/mutants/I-CS1.patch` makes the quorum 1.
  `run-mutant.sh I-CS1` reports KILLED: the PUT to the leader returned
  200 where D-5 requires `quorum lost`.
- D-5 denies fabric on configured peers, so it would not have caught the
  cap. The unit test does.

**Verdict: WIRED, data half only.** The metadata half has an enforcement
point but no tagged scenario: the intent quorum in `put_intent_and_fan`
for S3 and native writes, and the synchronous emit for POSIX.

**Corrected the same day: this was `I-L5`'s evidence, not `I-CS1`'s.**
- Lean's `I_CS1` states the metadata half: an acknowledged delta is in
  the log or the intents, plus POSIX read-after-sync.
- The chunk quorum is `I_L5`: a referenced chunk is durable. The `I-L5`
  row names "`min_acks` peers" outright. Under step 2's rule, the row
  speaks for the Lean lemma.
- The point, the caller, D-5's tag and the mutant (now `I-L5.patch`)
  moved to `I-L5`. The mutant was re-run under that name.
- `I-CS1` is back to UNCHECKED. Its point is the intent quorum gate in
  `intent_fan_coalescer.rs::flush_batch`. It has no scenario, because
  the fabric deny knob blocks only `PutFragment`.

**No Anneal unit for the quorum decision.** No lemma counts a write's
replicas. Chunks are `durable`, a Bool, and an acknowledged delta is "in
the intents". So a bridge from `acks >= min_acks` would only restate its
own hypothesis, the reason `I-K6` was deferred. Making the count a
theorem-level fact is a model change, and was not taken.

**`I-CS1` on its own point (same day).**
- New test knob: `POST /admin/test/intent/deny-incoming/{0|1}`, behind
  the server's existing test-knob gate. A node with it set answers every
  incoming `intent_put` batch with `false` per intent.
- New scenario: "Write is not acknowledged without a 2-of-3 intent
  quorum", tagged `@lemma:I-CS1`. It denies intents on both followers
  and leaves the chunk fabric open. Its PUT step requires `intent quorum`
  in the error, so a chunk-side refusal cannot pass it.
- Baseline on the real code: 1 scenario, 6 steps passed.
- `verification/mutants/I-CS1.patch` makes the coalescer's shortfall
  branch ack. `run-mutant.sh I-CS1`: KILLED (the PUT returned 200).
- **Verdict: WIRED, decoupled-ack half.** The POSIX synchronous emit and
  POSIX read-after-sync, the lemma's second conjunct, have no tagged
  scenario.

### Steps 3–4 on PROVEN-ONLY rows, batch 1: view pin kernel (2026-12-15)

The kernel is called from shipped code in both rows, but the feature it
guards is not built, so it never decides. Verdicts stay PROVEN-ONLY.

- **`I-V4`.** No production path acquires a read pin.
  - `view.proto` has the messages but no RPC.
  - Only acceptance steps call `acquire_pin`.
  - `protects_sequence` has no production caller.
  - Log GC uses the consumer-watermark floor, which ignores pins.
  - The lemma's pin half holds vacuously.
- **`I-CS2`.** The read path calls the staleness kernel only for a
  `BoundedStaleness` view. The server creates a single `ReadYourWrites`
  view, and nothing else creates views.
- **Decided (owner): UNBUILT, not built now.** `I-V4` against #333 and
  `I-CS2` against #334. Their units and bridges stand, so building the
  feature takes either row straight to steps 3–4.

### Steps 3–4, batch 2: tenant policy kernel (2026-12-15, step 3 reading)

Every kernel call in this batch goes through a `kiseki-control` wrapper,
and none of the four wrappers has a production caller: `can_gc_chunk`,
`effective_staleness`, `validate_cache_ttl` and `check_org_id_isolation`.
For each lemma, here is what decides on the shipped path:

- **`I-C2`, `I-C2b`: re-implemented.** Chunk GC filters
  `refcount == 0 && retention_holds.is_empty()` in `kiseki-chunk`
  (`store.rs:704`, `persistent_store.rs:962`), beside
  `can_gc_chunk_with_hold`. `kiseki-chunk` cannot call the kernel: the
  module graph allows it `common`, `crypto` and `block` only, and
  `kiseki-control`'s ADV-3 firewall keeps the control plane off the data
  path.
- **`I-K15`: re-implemented, if at all.** `kiseki-keymanager`'s `KeyCache`
  takes a TTL without calling `cache_ttl_valid_secs`. The keymanager does
  not depend on `kiseki-control`.
- **`I-K9`: not built.** No shipped read applies a compliance staleness
  floor; nothing on the read path names HIPAA. This is the same missing
  feature as #334.
- **`I-T1`: callable.** The gateway depends on `kiseki-control` and
  compares tenants inline (`mem_gateway.rs:1819`). Mapping the bridge's
  cache-fill hypothesis to that check is still to be read.

**The structural point:** a kernel that a data-path crate must call cannot
live in `kiseki-control`. Wiring the GC and TTL kernels needs the pure
functions moved below the firewall, and their Anneal unit retargeted.

**Decided (owner, same day): no move.**
- The two kernels are one-liners: `refcount == 0 && !held` and
  `5 <= secs <= 300`. Moving them would make the rows ENFORCED while the
  proof only restates the one-liner.
- `I-C2`'s substance is the bridge's assumption (`GcByKernel`): the
  refcount is positive while anything references the chunk. No unit proves
  that.
- So `I-C2`, `I-C2b` and `I-K15` stop at WIRED, with a scenario and a
  mutant on the shipped decision. Their notes say the unit adds no proof
  beyond the one-liner.
- `I-K9` is UNBUILT against #334.
- **Rule for the remaining PROVEN-ONLY rows:** before wiring, check whether
  the kernel encodes a non-trivial rule. A proof counts only where it does.

**`I-K15`: UNBUILT against #332.** No shipped path obtains or caches a
tenant KEK. `KeyCache` is built only in its own tests, so there is no TTL
to bound. The cache arrives with ADR-003 Rev 2.

**`I-C2`, `I-C2b`: the shipped deletion is the orphan scrub, not `gc()`.**
- Nothing in production calls `ChunkOps::gc` (the `refcount == 0 &&
  holds.is_empty()` filter).
- Chunks are physically deleted by
  `kiseki-chunk-cluster/src/scrub.rs::OrphanScrubPolicy::evaluate`, which
  deletes a chunk when it has no live `cluster_chunk_state` row and is
  older than `DEFAULT_ORPHAN_TTL` (24 h).
- `LogChunkOracle` counts a tombstoned row as no row.

**`I-C2b` looks violated, by reading; not yet reproduced.**
1. `SetRetentionHold` is served by the shipped `ControlService` and
   returns OK.
2. It records the hold only in `kiseki-control`'s in-memory
   `RetentionStore`.
3. `cluster_chunk_state` has no hold field, and nothing passes the hold to
   the chunk stores or to the scrub.
4. So a chunk under an accepted hold is tombstoned when its refcount
   reaches 0, then deleted by the scrub after 24 h.

Owed, under rule 4:
- a failing test that reproduces this;
- a design choice of where a hold must live for the scrub to see it.
  That choice is the architect's.

`I-C2`'s refcount half has an enforcement point (the tombstone on
refcount 0, and the oracle) but no falsifying scenario yet:
`chunk-storage.feature:168` would not fail if a still-referenced chunk
were tombstoned.

**Owner, same day: land the sweep.** Classify every row against the code,
record what is broken with an issue, and leave fixes to step 6.
`I-C2b` is UNBUILT against #335.

### Step 3 sweep: the PROVEN-ONLY rows (2026-12-15)

| Lemma | Kernel on the shipped path? | Verdict |
|---|---|---|
| `I-A1` | yes: `AuditLog::append` takes `next_audit_sequence` | WIRED; ENFORCED candidate |
| `I-A2` | yes: `/admin/audit/query` filters through `include_in_tenant_export` | WIRED; ENFORCED candidate |
| `I-L4` | no: `gc_boundary` re-implements the minimum over consumers | WIRED (stops there) |
| `I-C2` | no: tombstone on refcount 0, plus the orphan scrub | WIRED (stops there) |
| `I-T1` | no: the read path compares tenants inline | PROVEN-ONLY; bridge mapping not read |
| `I-CC12` | no: nothing calls the wipe, nothing marks a key destroyed | UNBUILT (issue to file) |
| `I-V4`, `I-CS2`, `I-K9`, `I-K15`, `I-C2b` | see above | UNBUILT |

Of the 11 PROVEN-ONLY rows, two have a kernel that decides on the shipped
path: `I-A1` and `I-A2`. Only they can become proof-backed without new
code. The other WIRED rows need a scenario and a mutant (step 4).

### Step 3 sweep: clause (A), UNCHECKED rows (2026-12-15)

Read by a delegated agent; the load-bearing claims were re-checked.

- The shipped audit log is one in-memory `AuditLog`.
- Only `repair_chunk`, cross-tenant audit reads, `/admin/keys/shred` and
  security-downgrade banners append to it.
- **UNBUILT against #336:** `I-A6`, `I-A7` (partly recorded), `I-D2`,
  `I-N6`, `I-NG7`, `I-NG23`, `I-T4c`, `I-WA8`.
- **`I-A3` stays UNCHECKED.** Its Lean statement (plaintext confinement)
  has no decision point to bind.
- Not checked: route (c) for topology, and `I-A4`'s audit-before-prune.

### Step 3 sweep: clauses (R) and (T), UNCHECKED rows (2026-12-15)

Read by a delegated agent; the load-bearing claims were re-checked.

- **Shipped reads do not go through views.** Every surface reads
  `CompositionStore::get`, including the volatile overlay. The one view
  holds a watermark and gates nothing that fires.
- **UNBUILT against #337:** `I-V1`, `I-V2`, `I-V3`, `I-V5`.
  - `I-V1`: views are not GC consumers.
  - `I-V2`: reads come from the composition store, not log-prefix views.
  - `I-V3`: the read-your-writes gate is inert; `last_written_seq` is
    never written.
  - `I-V5`: perspective sequences are not built.
- **`I-V2` is owed a decision before any code.** Either the Lean read
  model must include the intent set, which ADR-047 serves from (analyst),
  or the code contradicts the lemma.
- **UNBUILT against #338:** `I-L14` and `I-L17`.
  - The shipped merge copies no deltas.
  - The shipped split commits the map change before the redistribution.
- **WIRED:** `I-X3`. Prunes are gated on every voter's hydrator position.

### Step 3 sweep: clauses (N), (D) and (O), UNCHECKED rows (2026-12-15)

Read by delegated agents; the load-bearing claims were re-checked.

| Lemma | Finding | Verdict |
|---|---|---|
| `I-Auth1` | no listener checks revocation; Raft is plaintext; S3/NFS fall back to plaintext | UNBUILT, #339 |
| `I-L7` | delta payloads, object names included, are persisted unsealed | UNBUILT, #340 |
| `I-T3` | the data-plane master key is the constant `[0x42; 32]`; no tenant KEK | UNBUILT, #109 |
| `I-WA5`, `I-CC12` | telemetry is a stub; the client never detects a shred | UNBUILT, #341 |
| `I-K21`, `I-K6` | no Raft key-manager group; the data path ignores the key manager | UNBUILT, #109 |
| `I-N3` | a drain migrates no shards | UNBUILT, #342 |
| `I-L16` | merge retires without checking intents; nothing proposes `RetireShard` | UNBUILT, #338 |
| `I-K10` | the dedup kernel decides chunk ids, for the bootstrap tenant only | WIRED |
| `I-L1` | openraft log matching, multi-node only | WIRED |
| `I-L2` | the supervisor prunes only incorporated intents | WIRED |
| `I-L15` | single-shard retopo through control-plane Raft; gateway routing goes stale after split or merge | WIRED |

### Step 3 result (2026-12-15)

`lemma-obligations`: 14 WIRED, 29 UNBUILT, 1 PROVEN-ONLY (`I-T1`, fetch
path not traced), 1 UNCHECKED (`I-A3`, no shipped decision to bind),
0 ENFORCED.

**What it shows.** The theorem's lemmas mostly describe a system the
shipped server does not yet build. The largest gaps:
- the constant master key (#109), which makes every tenant's data keys
  derivable;
- plaintext transport and no revocation (#339);
- unsealed metadata (#340);
- an audit log that is in memory and records few classes (#336);
- reads that bypass views (#337);
- retopology that copies or checks nothing (#338).

**Scope of the evidence.** All findings come from reading the code. None
was reproduced. Each issue names the failing test owed first, under
rule 4.

**Not done.** The amended exit asks for "an open issue and escalation"
per UNBUILT row. The issues exist; per-row escalation files were not
written.

**Owed before any code:**
- `I-V2`: whether the read model includes the intent set (analyst).
- `I-L2`: whether the intent set is per-shard or per-replica (analyst).
- `I-L7`: whether the Lean payload kind covers metadata (analyst).

**Next: step 4** for the 14 WIRED rows, as a scenario plus a mutant each.
`I-A1` and `I-A2` can also become ENFORCED.

**Owner, same day: two obligations added to the exit, and the order fixed.**
- **Escalations before the plan closes.** Each UNBUILT row needs an issue
  and an escalation. Write one escalation file per issue, naming its rows:
  #109, #332, #333, #334 and #335–#342. Each file gives the failing test
  owed and the layer that owns the fix. Until they exist, step 3 is not
  closed against the exit.
- **Analyst questions run beside step 4, not before it.** `I-V2` and
  `I-L7` gate step 6 code, not scenarios. `I-L2` is a WIRED row, and its
  scenario depends on the answer, so it goes last in step 4.
- **Step 4 order:** `I-A1`, `I-A2` (ENFORCED candidates), then `I-X3`,
  `I-L4`, `I-C2`, `I-K10`, `I-L1`, `I-L15`, and `I-L2` last.

### Step 4 progress

- **`I-A1`: ENFORCED (2026-12-15), the first row to reach it.**
  - Scenario: two refused repairs on a real cluster; both events remain,
    with strictly increasing sequences.
  - Mutant: the kernel call is replaced by one that stops advancing.
    Killed on the ordering assertion.
  - A first mutant (every sequence 0) was killed only because `query`
    hides sequence 0. It was replaced: **a kill must land on the
    assertion that states the lemma.**
- **`I-A2`: stays WIRED.**
  - The step 3 claim that its kernel decides was wrong. A probe mutant
    that makes `include_in_tenant_export` always admit SURVIVED the
    scenario.
  - Isolation on the shipped path is decided by `AuditLog::query`'s
    per-tenant shard, which no unit verifies. The kernel only filters
    peer replies.
  - The point moved to `store.rs::query`. The store mutant is killed.
  - Lesson for the remaining rows: step 3's "the kernel decides" is a
    reading. Step 4 checks it with a kernel-only probe mutant before any
    ENFORCED.
- **`I-X3`: WIRED with a killed mutant (2026-12-15).**
  - A follower's hydrator is held behind while the watermark round runs
    every 500 ms. On resume the follower must serve every object.
  - Mutant: prune to the most advanced voter, not the least. Killed: the
    follower answered 404.
  - No kernel decides the rule, so the row is tested, not proven.
  - New test knob: `POST /admin/test/hydrator/pause/{0|1}`.
- **`I-L4`: WIRED; its mutant SURVIVED (2026-12-15).**
  - The hydrator is the only consumer a shipped shard registers, so the
    minimum over consumers is degenerate.
  - A mutant that prunes 3 past the slowest consumer survives: the prune
    fires only on a watermark advance, and the scenario creates no
    advance during a catch-up.
  - The deciding rule is `I-X3`'s (killed). The view and audit
    conjuncts have no consumer (#337; `I-A4` not checked).
  - Not tagged: a scenario that does not kill the row's mutant is not
    its falsifier.
- **`I-C2`: WIRED → UNBUILT against #343 (2026-12-15).**
  - The falsifier's precondition failed on a real cluster: two identical
    objects share one chunk at cluster refcount 1. Deleting one
    tombstones the chunk, and the scrub will then delete the survivor's
    data.
  - A dedup hit never calls `increment_chunk_refcount`, which has no
    production caller.
  - The scenario is parked `@deferred-feature` as step 6's failing test.
  - Escalation owed with the others.
- **`I-K10`: WIRED with a killed mutant (2026-12-15).**
  - The scenario requires that no chunk id equals the unkeyed hash of its
    plaintext piece.
  - Mutant: drop the tenant key from keyed BLAKE3. Killed.
  - Tested, not proven: no kernel decides the id form.
- **`I-L1`: WIRED with a killed mutant (2026-12-15).**
  - Every node's own `ReadDeltas` must be byte-identical once the tips
    meet.
  - Mutant: apply stamps the replica's local wall clock. Killed.
- **`I-L15`: WIRED (2026-12-15).**
  - The split scenario now requires every node to know the new shard by
    id.
  - Mutant: skip the control-plane `RecordSplit` proposal. Killed at the
    `SplitShard` RPC, not at that assertion: no node, the serving one
    included, can create the shard without the log.
  - A per-node divergence mutant would need the apply hook, which is in
    the owner's WIP file. Not written.
- **`I-L2`: WIRED with a killed mutant (2026-12-15).**
  - The leader's committer is held, a write is acknowledged, the leader
    is killed, and the new leader must serve the write.
  - Mutant: prune every local intent. Killed (404).
  - The first baseline failed on a harness slip, not a defect:
    `ClusterHarness::leader_id` asks node-1, which was the killed leader.
    The step now asks a surviving node.
  - New test knob: `POST /admin/test/incorporate/pause/1` (and `/0`).
- **Step 4 is complete for every WIRED row.**
  - `I-A1` is ENFORCED.
  - `I-A2`, `I-X3`, `I-K10`, `I-L1`, `I-L15` and `I-L2` are WIRED with
    killed mutants, alongside the earlier `I-K1`, `I-K2`, `I-L3`,
    `I-CS1` and `I-L5`.
  - `I-L4` is WIRED with a surviving mutant, explained in its row.
  - `I-C2` moved to UNBUILT (#343).
  - No further ENFORCED candidates. `I-A2` and `I-L4` are the only
    WIRED rows with both a unit and a bridge, and step 4 showed that
    neither kernel decides on the shipped path. Every other WIRED row
    lacks a unit or a bridge.
- **Escalations written (2026-12-15).** One file per open issue, each
  naming its obligation rows (generated from the table), the layer at
  fault, the failing test owed and the decision owed:
  `specs/escalations/2026-12-15-{data-plane-master-key-is-a-constant,
  read-pins-are-not-built, bounded-staleness-views-are-not-configurable,
  retention-hold-does-not-reach-chunk-deletion,
  most-audit-event-classes-are-never-recorded, shipped-reads-bypass-views,
  merge-copies-no-deltas-and-split-is-not-atomic,
  transport-revocation-and-plaintext, delta-payloads-are-unsealed,
  telemetry-and-client-shred-detection-not-built, drain-migrates-no-shards,
  dedup-hit-does-not-raise-the-refcount}.md`. #332 was already covered by
  `2026-12-15-tenant-kek-wraps-no-secret.md` and
  `2026-12-15-shred-compliance-kernel-inverts-adr-010.md`.
- **Build caveat, all step 4 runs.**
  - Servers were built from the working tree, so they carry the owner's
    uncommitted GH #192 WIP (`runtime.rs`, `cluster_control/store.rs`:
    an apply-hook flag and debug log for a late hydrator attach, plus a
    unit test).
  - By reading, it changes nothing these scenarios exercise. Not
    re-run at HEAD.
- Harness: `ClusterHarness::start_with_env` adds per-cluster server
  environment. I-A2 runs on its own 3-node cluster with
  `KISEKI_AUDIT_CROSS_TENANT_READ`, because the default cluster must
  keep refusing (the I-A3 scenario).

### Analyst answers to the three step 3 questions (2026-12-15, recommendations)

Read by a delegated analyst; the claims that change the picture were
re-checked. These are recommendations. The owner decides.

- **`I-V2`: the spec is right and the code contradicts it.**
  - D5 says intents are "durable but not yet visible". (R) reads log
    prefixes, and the Lean matches that.
  - ADR-047 §6 says an S3 GET before apply "may 404".
  - The read-your-intent behaviour comes from #226 P4's volatile overlay,
    not from ADR-047. The overlay row is created **before** the intent
    quorum (`mem_gateway.rs:3208`, then the fan at `:3523`), so a reader
    can see a write that is never acknowledged.
  - Recommended: gate overlay visibility on incorporation, and serve
    object read-your-writes through `I-V5`. No spec change.
  - ADR-047 Follow-up 4 ("pending-intent resolve") contradicts its own §6
    and should be struck.
- **`I-L2`: the intent set is per shard, abstracted over replicas.**
  - Evidence: D2b; `TheoremModel.lean`'s `intents` versus `replicas`;
    `BridgeDecoupledAckRaft`'s `heldB` filter.
  - The recovery filter drops only the leader's gathered copy, so `I-L2`
    holds. The filter is a progress (P) defect, and it exposes `I-L16`.
  - Not checked: whether any path deletes a peer's copy without
    incorporating it. Only that would make it a (D) violation.
  - `I-L2`'s scenario therefore targets the per-shard reading.
- **`I-L7`: object names are confidential, so the shipped payload breaks
  `I-L7`.**
  - D12 and I-K3 put names in the encrypted payload.
  - Size, composition id, namespace and perspective sequence could become
    header fields, but only after I-K3's header list is amended (an I-K14
    carve-out is needed for size).
  - Seen in passing, by reading: `DeltaHeader.hashed_key` is documented as
    `sha256(parent_dir_id || name)`, an unkeyed hash of a confidential
    name in a cleartext header. Recorded on #340; nothing chased.

### Step 0: split-execution trade-off (2026-12-15)

The evaluation is in the escalation
(`2026-12-15-split-writes-two-raft-groups-from-one-leader.md`). It
recommends option 1: run the split on the source shard's leader, and
forward only the control-plane write through one node-certificate-only
RPC. The same RPC would fix the second failure the evaluation found:
**25 of 28 node boots** in Tier 2 run 3 failed ADR-049 phase 5a's
`UpsertNodeInventory` with "has to forward request to: None".

The decision is the owner's. Ordering and rollback stay open under every
option.

### Step 0: split routing built (2026-12-15)

Option 1 is in code; the escalation's "Built in Phase 24 step 0" section
lists what changed, the checks run and what stays owed.

- Failing test first: "SplitShard succeeds when the source shard's leader
  does not lead the control plane" separates the two leaders with a
  test-only transfer-leader knob. It failed at SplitShard ("leader
  unavailable") before the change and passes 7/7 after it.
- Regressions run: the five `SplitShard` scenarios, "A split's new shard
  is enumerable…", all 20 `storage-admin.feature` scenarios, `make`.
- The I-L15 mutant patch named the removed `submit_with_leader_retry` call
  and no longer applied; it is regenerated against `submit_control` and
  re-run in the next commit.
- **Step 0 exit is still not met.** Of its three blockers only the split
  is addressed. The 20-node start is not root-caused and #99 is not
  settled, so three green Tier 2 runs are not yet expected. Tier 3 has
  not run.
- Tier 1 flake seen once in `make`: `kiseki-transport`
  `health::tests::reprobe_after_interval` (asserts "too soon" against a
  10 ms interval). It passed 3/3 alone; not filed.

### I-T1 traced (2026-12-15)

The last PROVEN-ONLY row is now UNBUILT. No shipped client fills a library
plaintext cache, so the bridge's hypothesis has nothing to bind to; the
only plaintext a client keeps is the FUSE page cache, filled through the
gateway's inline tenant compare, and that compare cannot fire because S3
serves every request as the bootstrap tenant (#117; shipped-surfaces
escalation row 1). Evidence in the `I-T1` row. Read, not run: no mutant was
built, since no shipped surface can present a second tenant.

Gate tally: 1 UNCHECKED (I-A3), 31 UNBUILT, 0 PROVEN-ONLY, 12 WIRED,
1 ENFORCED.

### I-A3 read (2026-12-15)

The last UNCHECKED row is UNBUILT against #336. Every shipped audit
`description` is system-level; no emitter copies tenant data, because no
data-path event is recorded. The lemma holds by absence and no check
exists to mutate. Read, not run.

Tally: 0 UNCHECKED, 32 UNBUILT, 0 PROVEN-ONLY, 12 WIRED, 1 ENFORCED.
One row misses the amended exit: **I-L4 is WIRED with a surviving mutant.**
Next: a scenario that requires a hydrator-paused replica to catch up after
GC runs, which `gc_boundary` +3 should break; else I-L4 is demoted.

### Step 0: Tier 2 run 4 (2026-12-15, `43a9cb60` + working tree)

- Tier 1: 2,738 + 120 passed; 251 smoke scenarios passed.
- Slow units: 15 of 16 passed. `kiseki-composition`
  `gateway_put_serializes_on_the_journal_mutex` failed at 1.73x under
  concurrent load and passed 3/3 alone. `make test-slow` stops at the
  first failing stage, so **the full BDD suite did not run**.
- Fix: the `slow` nextest profile now runs each test alone
  (`threads-required = "num-cpus"`); its tests are timing probes that
  measured each other. 16/16 passed serially in 258 s (was 73 s).

### I-L4 killed (2026-12-15)

New scenario "Pruning never passes the slowest consumer while another
catches up (I-L4)": two followers paused at different positions, so the
watermark advances to the slower one's position with live deltas above
it. The `gc_boundary` +3 patch that survived I-X3's scenario is KILLED
here, at the lemma's assertion (404 on the second follower). Baseline
10/10; I-X3's baseline re-run 7/7 after its check moved into a shared
helper; `make` green.

**Every row now meets the amended exit:** 1 ENFORCED (I-A1), 12 WIRED, each
with a killed mutant, and 32 UNBUILT, each naming an open issue.

### Owner decisions on the analyst answers (2026-12-15)

The owner accepted the three recommendations ("yes"):

- **`I-V2`:** the spec stands; the code is wrong. Step 6 gates the #226
  P4 overlay on incorporation and serves object read-your-writes through
  `I-V5` (#337). ADR-047 Follow-up 4's "pending-intent resolve" is struck
  in this turn.
- **`I-L2`:** per-shard reading confirmed; no change.
- **`I-L7`:** object names are confidential; the shipped cleartext payload
  breaks `I-L7` (#340). Moving any field into the header needs an `I-K3`
  amendment first, which is not made here. The unkeyed `hashed_key`
  observation stays on #340.

### Step 5: inventory (2026-12-15, delegated read, partly re-checked)

- No test calls a `*_kernel.rs` function directly; every candidate reaches
  the kernel through a production wrapper. Of 24 units, 13 have candidates.
- **Rule applied (decided here):** a test stays if it checks anything the
  unit's `Proof.verify` does not prove: an enum or code mapping, a tag
  scan, error wording, a config default. That keeps all 21 tests the
  inventory marked UNCERTAIN. Only example-only tests of a pure
  pass-through are deleted; one smoke test per function stays.
- The inventory proposed 14 deletions. Each is re-read before it goes.
  **First correction:** `compute_initial_shards_cap` stays, as the only
  test pinning the default cap 64; the report wrongly said the 3-node
  test pins the defaults.
- Deletions wait until Tier 2 run 5 finishes, so the run tests one tree.

### Owner decisions on #109, #338, #342 (2026-12-15)

- **#109:** fail-closed. Key from the system key manager (ADR-007); short
  boot retry, then up but not ready and refusing data, retrying in the
  background; keep serving on the in-memory key if the key manager is lost
  later. `/health` must reflect key presence. Details in the escalation.
- **#338:** `MergeShards` is refused until copy and retire are wired.
- **#342:** drain is refused until execution is wired.

All three are step 6 work, each from a failing test, after Tier 2 run 5
and the step 5 deletions. #109 first needs the key-manager fetch path.

### Step 0: Tier 2 run 5 (2026-12-15, `35feaf22` + owner WIP)

- Tier 1 2,738 + 120, 251 smoke; slow units 16/16 (serial, 256 s) plus
  3/3 TLS-peer; full BDD **383 of 384**.
- The split scenarios, including the new leader-separation one, the I-L4
  scenario and the #99 scenario all passed.
- **The one failure is the 20-node start, at node-10 again** (`/health` on
  its metrics port unanswered for 60 s): 3 of 4 full runs, always node-10.
  Nodes spawn one at a time and the first nine come up. It is now the only
  step 0 blocker seen in a run.
- Live load sampled mid-BDD: 16 `kiseki-server` processes, 1.4 GB RSS in
  total, ~70 threads each. Memory is not the limit.
- The `data_port + 50` clash costs the *earlier* node its fabric TCP
  listener, not node-10 (the later reservation holds the port). Not the
  cause; still a defect (#161). Also seen while reading: a fabric TLS build
  failure falls back to plaintext (`runtime.rs:3482`, HEAD), fail-open.

### Step 5: deletions (2026-12-15)

Twelve tests deleted; each re-read against its wrapper before removal.
Covering unit in brackets; each is proven by that unit's `Proof.verify`.

| Deleted test | Covered by | Kept smoke test |
|---|---|---|
| `versioning.rs` `forward_compatible`, `incompatible_old_reader` | `inplace_format_versioning` (ADR-004) | `compatible_same_version` |
| `shard_inline_threshold.rs` `formula_divides_budget_…`, `formula_clamps_to_floor_…` | `inplace_shard_inline_threshold` (I-SF1) | `formula_handles_zero_file_count…`; the floor > ceiling test stays (outside the proof's precondition) |
| `event.rs` `advisory_audit_growth_triggers_safety_valve` (exact duplicate) | `inplace_audit_policy_kernel` (I-A5) | `audit_gc_safety_valve_triggers` |
| `event.rs` `audit_backpressure_throttles_when_enabled_and_behind` (subsumed) | `inplace_audit_policy_kernel` (I-A5) | `audit_backpressure_tenant_scoped` |
| `pool.rs` `effective_inline_threshold_clamps_to_floor` | `inplace_crush_placement_kernel` | `…_clamps_to_ceiling` |
| `shard_topology.rs` `compute_initial_shards_floor`, `…_custom_multiplier` | `inplace_shard_topology_kernel` (I-L10) | `…_default_3_nodes`, `…_cap` |
| `tests/raft_shard_store_topology.rs` `adr_033_default_for_3_node_…` (duplicate) | same | `…_default_3_nodes` |
| `split.rs` `should_split_detects_delta_…`, `…_byte_ceiling_breach` | `inplace_split_merge_kernel` (I-L6) | `should_split_returns_false_below_thresholds` |

- Kept against the inventory: `audit_gc_safety_valve_defers_within_threshold`
  (the only test of the `Defer` branch of an unproven bool→enum mapping)
  and `compute_initial_shards_cap` (the only pin on the default cap 64).
- `kiseki-log` lost its now-unused `kiseki-control` dev-dependency.
- `operational.feature` comments that pointed at two deleted tests now
  point at the kept ones.

### Step 0: node-10 is ready; the harness does not see it (2026-12-15)

A BDD-only run with node logs at `info` and an external watcher on
node-10 of the 20-node cluster (383/384 again, same failure):

- node-10 spawned at 20:36:19, logged "metrics + admin UI server
  listening" on `127.0.0.1:29047` at 20:36:24.7, and the **watcher got
  HTTP 200 from `/health` at 20:36:26**.
- The harness reported that URL "never reached ready within 60s" and sent
  SIGTERM at 20:37:55: 96 s after spawn, **36 s past its own deadline**.
  The probe task was not polled on time.
- `wait_for_admin` gave up on waking past the deadline without probing
  again, used no per-request timeout and discarded every error.
- Refuted on the way: no node's `data_port + 50` listener held 29047.
  (One did take `0.0.0.0:29048` while node-10's Raft listener held
  `127.0.0.1:29048`; both bound.)
- **Fixed:** the probe now times out each request at 2 s, always probes
  once more at the deadline, and reports its probe count, elapsed time and
  last outcome.
- **Not checked (hypothesis):** why the harness task starves. cucumber
  runs four scenarios concurrently, and synchronous work in steps (for
  example `NodeHandle`'s `Drop`, up to 1 s of `std::thread::sleep` per
  node) may block the runner. If so, other wall-clock deadlines in steps
  are exposed too.

### Step 0: Tier 2 runs 6 and 7 (2026-12-16, `35f858c2` + owner WIP)

- **Run 6 does not count.** The previous session ended mid-BDD and `make`
  was terminated; its last ~400 log lines hold 9 failed steps that the
  teardown may have caused. Before that, the 20-node start passed.
- **Run 7: red, 382/384.** Tier 1 2,726 + 120, smoke 251/251, slow units
  16/16, TLS 3/3 all passed. **The 20-node start passed** (second run in
  a row with the probe fix). Two failures, both wall-clock bounds:
  - "1-node cluster degenerates to local-only (D-6)": `harness.rs`'s S3
    probe, "not ready within 30s". **Also failed in run 6.** The probe had
    the defect `wait_for_admin` had (no per-request timeout, errors
    discarded, no probe after a late wake), and the single server's
    stderr went to a pipe read only on early exit, so no evidence exists
    whether the server was ready. **Fixed:** same probe shape as
    `wait_for_admin`; with `KISEKI_HARNESS_LOG_DIR` set, stderr goes to
    `single-s3-<port>.log` there. Cause not yet known.
  - "Throughput scales with shard count": "baseline write: Unavailable".
    In-process `RaftTestCluster`; `write_delta` allows 5 s to find a
    leader and 5 s to commit. First failure in the six logged runs. Run
    6's "Write latency within SLO" (p99 6.6 s against a 5 s rig bound) is
    from the same in-process group. **Not changed:** both fit the
    unverified starvation hypothesis above; neither has evidence yet.
- 13 GB of cluster data dirs leaked by killed runs (their `Drop` never
  ran) were deleted from `target/bdd-tmp`.

### Step 6, item 1: #343 fixed; I-C2 UNBUILT → WIRED (2026-12-16)

- Red first: two state-machine unit tests (a dedup hit left refcount 1
  where 2 was owed; a doubled reference with a parked delete seeded 0
  where 1 was owed), and the I-C2 scenario, recorded failing in step 4.
- Fix `86b232a4`: `apply_chunk_refs` counts every reference a Create adds,
  on all three apply paths. Unit tests green, `kiseki-log` 276/276, the
  scenario 8/8 on a 3-node cluster, `make` green.
- Mutant `verification/mutants/I-C2.patch` (tombstone on any decrement):
  **killed** at the scenario's own assertion. Row now WIRED; gate 31
  UNBUILT, 13 WIRED, 1 ENFORCED, 14 with a tagged scenario.
- Left open, listed in the escalation: cross-tenant identical content and
  multipart are untested end to end; a Create referencing a tombstoned
  row revives it after `DeleteFragment` may have run; whether overwrite
  releases the old references is unchecked.
- GH #343 is not closed: the fix is local and unpushed.
- Also: `kiseki-transport` `reprobe_after_interval` flaked a second time
  in Tier 1 (10 ms margin); widened in `c968ac3b`.

### Step 6, item 2: #338, merge refused (2026-12-16)

- Owner decision implemented: `MergeShards` refuses with
  `FAILED_PRECONDITION` (naming the copy and retire phases and #338) after
  argument checks, before any forward, read or write.
- Red first: unit `merge_shards_is_refused_until_copy_and_retire_are_wired`,
  and the multi-node scenario "MergeShards is refused until its copy and
  retire phases are wired (GH #338)", which replaced the round-trip
  scenario that asserted success. Both green after; the scenario 8/8.
- Rows naming #338 (`I-L17` and others) stay UNBUILT: a refusal enforces
  no lemma. `docs/api/grpc.md` updated.

### Step 6, item 3: #342, drain refused (2026-12-16)

- Owner decision implemented: `POST /admin/drains` answers `409` naming
  `execute_drain` and #342, and records nothing.
- Red first: a router-level unit test (202 and the node Draining) and a
  real-cluster scenario. Both green after; the scenario 6/6.
- **Found:** the shipped server registers no nodes with the drain
  orchestrator, so every drain already failed as `unknown node`. The
  escalation's "records the request" held only in tests, and the operator
  docs (drain steers clients away; the rolling-upgrade steps) were wrong
  for the shipped server. Docs corrected.
- #109 is not started: its key sourcing is in `runtime.rs` (`:2221`,
  `:2902`, `:2998` at HEAD), which holds the owner's uncommitted GH #192
  work. Needs the owner.

### Step 0: Tier 2 run 8 (2026-12-16, `d8d01ee7` + owner WIP)

- **Red, 385/386.** Tier 1 2,729 + 120, smoke 251/251, slow units 16/16,
  TLS 3/3 passed. The 20-node start passed (third run in a row), and so did
  D-6, throughput scaling and the new I-C2, merge and drain scenarios.
- **The one failure: GH #99** ("every shard of that namespace elects a raft
  leader … within 20s"): 2 of 6 shards had no leader in node-1's view at
  the deadline. Passed in runs 5 and 7. Node logs (`run8/logs`) show:
  - all six shards were registered on all three nodes, but one after
    another over 11 s (07:15:54 to 07:16:05);
  - **both shards were initialized by their assigned leader**, so the
    step's panic text ("the assigned leader never called
    initialize_membership") is wrong for this run: it asserts a cause the
    step never checks;
  - `655b4055` was initialized 10 s after it was registered, and its first
    leader-side commit (`SetShardConfig`) came at 07:17:03; `a7bf3055`'s
    at 07:16:14.
  - **Not checked:** why the per-shard initialization lags registration
    by up to 10 s, and whether node-1 lagged the leader in learning it.
- **Evidence caveat, all runs 5–8 and every scenario and mutant run on
  2026-12-15/16:** servers were built from the working tree, which holds
  the owner's uncommitted `runtime.rs` / `cluster_control/store.rs`
  change (a post-attach hydrator drain, GH #192, issue closed 2026-06-10).
  It compiles against HEAD and touches the boot path, not these
  scenarios' steps, but no run measured HEAD alone. Owner asked
  (2026-12-16) whether to commit, stash or drop it.

### Owner WIP committed (2026-12-16)

- On the owner's instruction the uncommitted `runtime.rs` /
  `cluster_control/store.rs` change was committed as `12d353b2` under a new
  issue, GH #344 (#192 is closed). From here HEAD is the tree the tests
  run on; the caveat above applies to runs 5–8 and the scenario and mutant
  runs of 2026-12-15/16 only.
- `runtime.rs` is no longer off-limits, which unblocks #109.

### Step 6: #109 blocked on a missing component (2026-12-16)

- Starting the fix found its prerequisite unbuilt: no `kiseki-keyserver`
  (ADR-007), a per-node in-process key store that cannot be shared, and
  no key delivery channel (`FetchMasterKey` sends no key material). Recorded
  in the #109 escalation; owner asked how storage nodes are to obtain one
  shared key.

- **Owner decision (2026-12-16): #109 goes by option 1, building
  ADR-007's `kiseki-keyserver`** (mTLS-only delivery to node
  certificates, a binary in `kiseki-keymanager`, no migration, one
  keyserver per test cluster). Phases in the #109 escalation.

- **#109 phase 1 done (2026-12-16):** the key group's log is sealed at
  rest per node, never snapshotted (an in-memory state machine plus log
  purge would lose epochs, I-K21), forms and survives leader loss with
  three members, and runs over mTLS only. Details and the two items owed
  (CA-only admission, leader-only writes) are in the #109 escalation.
  `make` green: Tier 1 2,735 + 120, smoke 251.
- **#109 phase 2 done (2026-12-16):** `kiseki-keyserver` binary in
  `kiseki-keymanager`, mTLS-only gRPC, tested as a process. `make` green:
  Tier 1 2,739 + 120, smoke 251.
- **#109 phase 3 done (2026-12-16):** ADR-007 amended (delivery over
  mTLS to `fabric` certificates only; `keyserver` role on both ends of
  the group's Raft; log sealing and no-snapshot written down). Role
  checks in `kiseki-transport` `roles.rs`; two mutants killed. `make`
  green: Tier 1 2,742 + 120, smoke 251.
- **Owner decision (2026-12-16), #109 phase 4:** storage nodes use a
  separate keyserver-client certificate (`KISEKI_KEYSERVER_*`, falling
  back to the node TLS files); test clusters get one per node plus a real
  keyserver, data plane unchanged.
- **#109 phase 4 done (2026-12-16):** storage nodes fetch the master key
  from the keyserver over mTLS and fail closed (not ready, 503 on data,
  background retry); `[0x42; 32]` only behind
  `KISEKI_DEV_INSECURE_MASTER_KEY=1`. New `@smoke` scenario, red first and
  mutant-killed. Harnesses run one keyserver per cluster. `make` green:
  Tier 1 2,745 + 120, smoke 252. Compose and operator docs are phase 5;
  key rotation after boot is not handled. Details in the #109 escalation.
- **#109 phase 5 done (2026-12-16):** compose runs three keyservers
  (`docker-compose.keyserver.yml`), node healthchecks use `/health`,
  operator docs updated. Found and fixed: Raft over TLS refused hostname
  peers, so `docker-compose.3node-tls.yml` could never form a group.
  Validated by a local three-keyserver run plus a real node and by
  `docker compose config`; the compose stacks were **not run** (Docker
  build has no package mirror here). `make` green: Tier 1 2,746 + 120,
  smoke 252.
- **Decision (2026-12-16): #109's owed items do not block phase 6.** The
  constant is gone from production; what remains is availability after a
  rotation and hygiene, filed as GH #358 (nodes do not pick up a rotated
  key), #359 (keyserver response buffer not zeroized; followers do not
  forward `RotateSystemKey`) and #360 (single-server BDD harness spawns
  without PDEATHSIG). Shard-log Raft TLS stays with the transport
  escalation; the Tier 3 compose run is step 0's.
- **#109 phase 6 (2026-12-16), obligation rows:** I-K21 UNBUILT → WIRED
  (key group restart, disk-loss restore and compaction tests; mutant
  dropping `SnapshotPolicy::Never` killed). I-K6 stays UNBUILT, now
  reachable rather than vacuous, against #358. I-T3 stays UNBUILT against
  #332. I-K12 (family table) → PARTIAL (#359; its "unavailability blocks
  all chunk writes" text contradicts the owner's keep-in-memory decision,
  flagged for the analyst in the #109 escalation). No row became
  ENFORCED, so no Lean changed and `make verify-lean` was not needed.

### Step 0: Tier 2 run 9 (2026-12-16, `10c43b83`)

- **Red, 383/387.** Slow units 17/17 and 3/3, smoke 252/252. Failed:
  GH #99 (known); "Write latency within SLO"; "Tenant cert presented to
  fabric port is rejected (I-Auth4)" (node-1 of the 3-node mTLS cluster
  exited with status 1 before ready); "1-node cluster degenerates to
  local-only (D-6)" (S3 not ready within 30 s).
- I-Auth4 and D-6 passed in run 8 and pass alone now (2/2 each). This is
  the first Tier 2 run with a keyserver per cluster, so the change is a
  suspect, not cleared. The run kept no server logs; **cause not
  checked**. Run 10 captures them (`KISEKI_HARNESS_LOG_DIR`).

### Step 0: Tier 2 run 10 (2026-12-16, `741f630a`, logs in `target/test-tmp/run10/logs`)

- **Red, 355/387.** Units, slow units and smoke all green. 31 of the 32
  failures are two port collisions cascading through cached clusters:
  `1-node mTLS` node-1 lost its reserved NFS port (`EADDRINUSE`) and
  `3-node fast watermark` node-3 its S3 port; the 32nd is GH #99.
- The reservation that handed out the NFS port skipped two ports already
  bound, so something outside the reservation scheme binds in the
  20000–32700 band. Holder **not identified**; filed as GH #361.
- **The keyserver change is not implicated by the evidence**, though not
  cleared: boot time to the NFS bind is unchanged from run 8 (median
  5.3 s vs 5.2 s over 47 nodes, similar tail), and all 136 keyservers
  listened on ephemeral ports outside the band. Run 9's I-Auth4 and D-6
  failures had no logs; whether they were the same collision is unknown.
- **Owner (2026-12-16):** the in-band holder is most likely a
  kernel-locked zombie process on this machine from an earlier run,
  unkillable without a reboot. Runs 9 and 10 are therefore not evidence
  against the tree. Next Tier 2 evidence comes from CI (`bdd.yml`,
  `workflow_dispatch`) or from this machine after a reboot. #361 stays
  open for the harness hardening (pre-bound listeners, no cascade
  through a cached cluster).
- **Owner (2026-12-16):** push the branch and dispatch `bdd.yml` on it.
  Pushed `parity/phase-24`; run 49795900420.

### Step 0: Tier 2 run 11 on CI (2026-12-16, `fb2e78e6`, run 49795900420)

- **Red, two failures, neither a test of the change:**
  - BDD **386/387**. **GH #99 passed.** Failed: "No plaintext reaches a
    device (I-K1)": the step's own server exited with status 1 before
    ready, stderr tail empty, so no cause is recorded. It passed in local
    runs 9 and 10. Status 1 is what a listener bind failure gives (#361),
    but that is not shown.
  - Slow units 16/17: `fsync_isolation::shared_database_amortisation_
    under_concurrent_writers` refused to judge: "one durable append
    measured 0.133 ms — below the 0.200 ms floor, so this host has no
    real device barrier". A property of the CI runner, not of the code;
    the probe fails rather than skips there.
- Not a green run. The single-server harness keeps no stderr on CI, so a
  repeat would again be undiagnosable.
- **Why it was undiagnosable (2026-12-16).** The run's artifact holds 208
  `single-s3-*.log` files, every one empty. The server logs through
  `tracing` to stdout, which the harness sent to `/dev/null`; with
  `KISEKI_HARNESS_LOG_DIR` set, stderr went to the file and the early-exit
  tail read an empty pipe. Fixed in `83762984`: both streams go to the
  file and the error names it. Verified locally: the file now holds the
  server's log lines.
- **Run 12 dispatched** (2026-12-16, `83762984`, run 49843634859), the
  first Tier 2 run with #332 phases 4-6. Slow units: 16/17, the same
  `fsync_isolation::shared_database_amortisation_under_concurrent_writers`
  refusal as run 11 (0.088 ms against the 0.200 ms floor). Two CI runs
  out of two: GitHub's runners have no device barrier, so this probe
  cannot pass there. **Settled (2026-12-16, `702d3f68`):** it is a perf
  probe that asserts no bound, so it now follows the existing `measure_`
  convention (hand-run, excluded from every CI lane) as
  `measure_shared_database_amortisation_under_concurrent_writers`. It
  keeps its floor check, so a hand run on a host without a barrier still
  refuses to judge.
- **Run 12 BDD: 357/388, red.**
  - **29 of the 31 failures are one event.** The `1-node mTLS` cluster's
    node lost a port race at boot (`NFS bind 127.0.0.1:29005: Address
    already in use`, #361). The harness does not retry a singleton that
    failed to boot, so all 28 later scenarios that use it failed.
  - The other two:
    - a 20-node cluster whose node-4 never answered `/health` within 60 s;
    - "no control-plane leader" on the 6-node EC fan-out read.
    Both are in the known environment-flaky classes.
  - Passed: the `@lemma:I-K4`, I-K1 and I-K2 scenarios, the #109 keyless
    scenario, and the GH #99 6-shard election. I-K1 had failed run 11.
  - **No #332 regression is visible, but this is not a green run.** #361
    is now the largest single obstacle to step 0: one bind race costs 29
    scenarios.
- **Run 13: green** (2026-12-16, `9114d5f0`, run 49867114310), the first
  green Tier 2 run of step 0. Dispatched with owner approval after the
  #366 and #361 fixes.
  - BDD: 390/390 scenarios, 3,007/3,007 steps. The log holds no failed
    step at all, so no `@flaky` retry fired.
  - Slow units: 16/16 (workspace) and 3/3 (`kiseki-chunk-cluster`); the
    fsync probe is no longer in the lane.
  - **Step 0 needs two more green Tier 2 runs and one Tier 3.** One green
    run does not show the environment-flaky classes (the 20-node `/health`
    timeout, "no control-plane leader") are gone; they did not occur here.
  - Drift, not reconciled: `specs/fidelity/INDEX.md` and the root
    `CLAUDE.md` say the runner executes 370 scenarios; this run executed
    390 (run 12: 388). Scenarios were added since the 370 was derived.
- **Run 14: red, 392/393** (2026-12-16, `79e886a4`, run 49876829516).
  Slow units green. The one failure: "SplitShard succeeds when the source
  shard's leader does not lead the control plane", step "the bootstrap
  shard's leadership is moved off the control-plane leader" panicked with
  "no control-plane leader". Root cause: a harness race. The step read
  node-1's control-plane leader once, right after acquiring the cluster,
  and panicked if node-1 did not know it yet; the loop after it already
  waited. Fixed by waiting up to 30 s for node-1 to report both leaders.
  The scenario passes locally after the fix; the race cannot be forced on
  demand, so run 14 is the red evidence. Run 12's "no control-plane
  leader" was a different source (the server's control-plane submit,
  `storage_admin.rs`, which retries to a deadline) and is not addressed
  by this.
  **Step 0 restarts its count: run 13 green, run 14 red.** Three consecutive
  green runs are still owed, starting with run 15.
- **Run 15: green, 393/393** (`c55e1baa`, run 49884213812). Run 16 is
  49889733949 at `41bb343d` (Raft mTLS).
- **Tier 3 attempted, not run** (2026-12-16, `make e2e` at `7de5e575`): the
  server image build failed at `apt-get update`, "Unable to connect to
  deb.debian.org:80" from inside the build container. A network limit of
  the session's environment, not a code result; no test ran. Owed: a run
  from an environment with network access.
- **Tier 3, second attempt** (2026-12-16): still no test result. With the
  image built on the host network (Docker's bridge has no outbound route
  on this host), the single-node stack came up and served `/health` 200
  with the keyserver's master key. Four harness defects stand between it
  and a run: the `/dev/tcp` healthchecks ran under dash and could never
  pass (fixed: `bash -c`); `make e2e` tears down without `-v`, so an old
  volume's pre-per-shard Raft log is refused at start (correctly); the
  fixtures run their own `docker compose up` and `docker build`, which need
  the bridge network; `.venv/bin/pytest`'s interpreter path is stale.
- **Tier 3 run (2026-12-16, `make e2e` at `1aee5b52` plus the Makefile
  fix): red, 34 passed, 1 failed, 3 skipped, 1 xpassed** (79 collected, 40
  deselected by `-m e2e`). The failure: `test_perf_nfs41_seq_write`, where
  `mount.nfs4` answered "Protocol not supported" and the client then hung
  past its 180 s budget. The same NFSv4.1 mount passed in three other tests
  in the run (`nfs41_seq_read`, `nfs41_basic_mount_and_read`,
  `pnfs_plaintext_fallback`). Not diagnosed; one run is not enough to
  call it a flake. Host fix that made the run possible: the LAN resolver
  answers `0.0.0.0` for some CDN A records, so Docker got IPv6
  (`/etc/docker/daemon.json`, owner). Makefile: `down -v` (a kept
  volume's old Raft layout is refused at start) and pytest via the venv's
  Python.
- **Tier 3 re-run: same result, 34 passed, 1 failed.**
  `test_perf_nfs41_seq_write` failed again, 2 of 2, so it is deterministic,
  not a flake: GH #375, recorded and left open. Step 0 asks for the Tier 3
  result recorded, not green, so it does not block the merge. Tier 2 run 16: green,
  394/394 at `41bb343d`. Run 17 is 49901933282 at `4359f078`.
- **Run 17: green, 394/394** (`4359f078`, run 49901933282). **Step 0 exit
  met:** runs 15, 16 and 17 are three consecutive green Tier 2 runs, and
  the Tier 3 result is recorded (34 passed, 1 failed, #375).

### Step 6: #358 scoped (2026-12-16)

I-K6: "rotation does not lose access to data encrypted under prior keys
until explicit cutover". Checked against the code:

- **What is wrong.**
  - A node fetches only the current epoch, once.
  - The gateway opens every chunk with that one key, whatever the
    envelope's `system_epoch`.
  - The delta codec refuses any other epoch.
  - So a node that restarts after a rotation loses every older chunk and
    payload. A node that does not restart never takes the new epoch.
- **What already exists.**
  - The keyserver's `CurrentEpoch` lists the retained epochs, and
    `FetchMasterKey` takes an epoch.
  - `SigningKeys::rotate` keeps a grace window; it has no caller.
  - `PnfsLayoutManager::rotate_mac_key` recalls layouts, by design.
- **The fix.**
  - A master-key ring (current epoch plus every retained epoch) replaces
    the gateway's single-key slot.
  - Seal uses the current key. Open selects the key by the envelope's
    epoch; an epoch the node does not hold is a retriable
    `ServiceUnavailable`, never an AEAD failure.
  - At boot the node fetches every retained epoch.
  - A poller (`KISEKI_MASTER_KEY_POLL_SECS`, default 30) mirrors the
    keyserver's list: it adds new epochs, promotes the current one, and
    drops epochs the keyserver has dropped (explicit cutover).
  - On promotion: the gateway and codec use the new key,
    `SigningKeys::rotate` runs, and the pNFS MAC rotates.
- **Tests first.**
  - Gateway and codec units: a chunk or payload sealed under epoch 1 opens
    after rotation to 2 while 1 is retained, and is refused as
    unavailable when it is not.
  - A BDD scenario on a running node: write, rotate on the keyserver,
    write again, read both, restart, read both.
- **Split off (implementer decision):** re-encrypting chunks under the new
  epoch (`rewrap_worker`, Rev 1 only, no production caller). I-K6 needs
  access to be kept, not re-encryption. Filed as #365.

### Step 6: #358 done locally; I-K6 UNBUILT → WIRED (2026-12-16)

- Built as scoped above (`1afc7d31`).
- **Checks:**
  - `make` green: 2,801 + 120 tests, 252 smoke scenarios.
  - The gateway rotation tests were red before the change. Their mutant
    (open with the current key only) is killed.
  - `@lemma:I-K6` passes. `verification/mutants/I-K6.patch` (boot
    fetches only the current epoch) is killed by `run-mutant.sh`.
  - A watch that never ticks is killed, run by hand.
- **The first version of the scenario let the boot mutant survive.** After
  a restart the watch fetched the missing epoch within a second, which
  hid the boot regression. The restart now turns the epoch checks off, so
  what the node holds is what boot fetched.
- **Found: #366.** On a single node an S3 object is 404 after any clean
  restart. The same happens on a server built before #332 (`a219c1dd`),
  so #332 did not cause it. The I-K6 scenario therefore checks the restart
  half through the `kiseki_master_key_*` gauges, not by reading old data.
- **Found: no operator path to a real rotation.** `kiseki-admin keys
  rotate` rotates the node's in-process key store, which seals nothing.
  The keyserver's `RotateSystemKey` admits only the `keyserver` role.
  Recorded in `docs/admin/key-management.md`; filed as #367.
- **Still owed:**
  - retiring an epoch (#365);
  - ~~the issue's multi-node test~~, done 2026-12-16: see the next entry.

### Step 6: #366 fixed, three single-node durability defects (2026-12-16)

#366 was a clause (D) failure: an acknowledged S3 object on a single node
was lost across a clean restart. It was three defects on the single-node
path, each hidden behind the one before it.

1. **No hydrator on a single node.** The S3 gateway acks with the
   composition row in the volatile overlay, and only the hydrator makes
   it durable. `runtime.rs` spawned the hydrator registry and its boot
   rebuild only when fabric peers were configured, so a single node never
   materialised an acked object. Every object was 404 after a restart.
   The registry now runs on every node.
2. **Inline payloads dropped.** With the decrypt cache on, an inline-size
   PUT's ciphertext lives only in the cache and in the append request's
   `inline_payloads`. The Raft store writes those on apply.
   `PersistentShardStore` used the trait default of
   `append_chunk_and_delta`, which forwards only the delta, so a small
   object had no durable copy at all. It now writes them to the small-object
   store, keyed by chunk id, before the delta (`with_inline_payload_store`).
3. **Chunk refs dropped.** `PersistedDelta` had no `chunk_refs` field;
   reload rebuilt every delta with none. A Create the hydrator had not
   applied before shutdown replayed as an object of the right size with
   no chunks, and read back as 200 with an empty body. It was intermittent:
   it depended on whether the hydrator's poll beat the SIGTERM. Since #332
   each ref also carries the wrapped object secret, so a lost ref is an
   unreadable object either way. The field changes the postcard layout; a
   store written before it fails to open, which is #332's cutover rule.

Checks run:
- New scenario `persistence.feature`, "An acknowledged S3 object survives
  a clean server restart": an inline-size and a 4 MiB object.
  - Red before fix 1 (404).
  - After fixes 1 and 2: red 4 of 6 runs (0-byte body).
  - After fix 3: green 6 of 6.
- I-K6's scenario reads both objects after its restart again. After fixes
  1 and 2 it was red 1 of 7 runs (the same 0-byte read); after fix 3,
  green 2 of 2.
- Unit tests in `persistent_store.rs`:
  - `chunk_refs_survive_restart` was red before fix 3 (`left: []`);
  - `inline_payloads_are_written_before_the_delta` fails against a
    mutant that skips the write.
- `kiseki-log`: 280 tests pass.
- `make` green: 2,803 + 120 tests, 252 smoke scenarios, every gate OK.
- Tier 2 not run.

Not established: whether the multi-node path loses anything the same way.
Its Raft log stores whole commands, so (3) should not apply there; that
was not tested.

### Step 6: #358's cross-node test (2026-12-16)

New scenario in `key-management.feature`, tagged `@lemma:I-K6`: "Every
node takes a master-key rotation and opens what another node sealed". It
runs on a dedicated 3-node cluster (`acquire_cluster_3_epoch_watch`,
epoch checks every second), because it rotates the cluster's keyserver.
- The shard leader stores one object, the keyserver rotates, and every
  node must reach the new epoch holding 2 epochs within 10 s.
- The leader then stores a chunk-size and an inline-size object.
- Both other nodes must read all three objects intact within 20 s: the
  chunk through the fabric, the inline envelope through the Raft apply,
  and the names through each follower's hydrator.

Checks run:
- Green (11/11 steps), twice.
- A mutant in which `master_key_for` ignores the envelope's epoch and
  opens with the current key was killed: "node-2 cannot read
  cross-before sealed by node-1: Ok(500)".
- `verification/mutants/I-K6.patch` (boot keeps only the current epoch)
  does not bear on this scenario, which has no restart; the single-node
  scenario still kills it.

Not run: a delta *authored* on a follower. Writes go through the shard
leader, so "a delta written on B hydrates on A" is covered with B as the
leader only.

### Step 6: #339, revocation and failing closed on the rustls listeners (2026-12-16)

The issue's claims were re-checked against the code first: `KISEKI_CRL_PATH`
was parsed and never read; S3 and NFS built their TLS config with
`.ok()?`, so any failure meant plaintext; the fabric TCP-framed listener
logged "TLS build failed, falling back to plaintext".

Fix: one helper, `runtime.rs::listener_tls`, for the S3, NFS (and pNFS DS,
which shares NFS's config) and fabric TCP-framed listeners. It reads the CA,
certificate, key and CRL and builds the config with
`server_config_with_crl`. Any failure is an error that stops the node; it
returns `None` only when TLS is not configured.

Checks run:
- Two new `@lemma:I-Auth1` scenarios in `authentication.feature`:
  - a node given an unreadable CRL path does not start, and the same
    certificates without the path do (the control);
  - the S3 listener refuses a client certificate the CRL revokes and
    answers an unrevoked one (a raw TLS session, so the TLS 1.3
    post-handshake refusal is seen).
- Both were red before the fix ("started anyway"; the revoked client got
  `HTTP/1.1 404`) and are green after, twice, with no harness log dir.
- A mutant building the config without the CRL was killed by the second
  scenario.
- The first version of the first scenario asserted that the error named
  the CRL. That text exists only when `KISEKI_HARNESS_LOG_DIR` is set, so
  it would have failed under `make`; replaced by the control boot.

Not covered:
- Per-listener fallback mutants: S3 alone falling back to plaintext would
  survive the start-up scenario, because the fabric listener still stops
  the node.
- NFS over TLS and the fabric TCP-framed listener have no revocation
  scenario of their own.
- Still open in #339: the CRL on the data-path and advisory gRPC listeners
  (tonic's `ServerTlsConfig` takes no CRL); TLS on the Raft listener and
  the advisory TCP stream; TLS on the native TCP-framed binding, which by
  reading refuses plaintext when TLS is configured and has no TLS, so it
  serves nothing.
- The CRL is read once at start-up.

I-Auth1 stays UNBUILT. Docs updated: `docs/admin/configuration.md`,
`deployment.md`, `key-management.md`, `docs/operations/troubleshooting.md`,
`docs/README.md`.

### Step 7: state machines captured (2026-12-16)

Two read-only passes read every Raft apply function and every lifecycle
transition site. Specs (`data-models/`): `ShardState` gains `Merging` and
`Retiring` plus its transition table; new `LogCommandSet`, `NodeState`,
`HydratorState`, `MultipartState`, `ViewState`; transitions on
`DeviceState`, `AdvisoryState`, `AccessRequestStatus`,
`FederationStatus`. `api-contracts.md` gains the key and control-plane
command sets. Docs: `raft.md` "What ships", `cluster-management.md`
merge, device and node notes. Disagreements:
`specs/escalations/2026-12-16-state-machines-spec-and-code-disagree.md`;
code defects #373, #374. Not checked: the docs pages beyond these two.

### Step 6 closed (2026-12-16, owner re-scope)

Built in step 6: #332, #358, #366, #361 (harness), #339 in part (CRL on
every storage-node TLS listener, fail-closed TLS, Raft mTLS), the I-CP6
ADR and model amendments. Left UNBUILT, each with its issue:

| Item | Issue |
|---|---|
| ADR-040 §D6.2 shard base transfer (design decided: hydrator pull, wipe-and-refuse; Lean model done; scaffolding in `git stash`) | #370 |
| Advisory-stream TLS, native TCP-framed TLS, keyserver gRPC CRL | #339 |
| Fallback-path namespace stall after a follower restart | #371 |
| Shard restart after a Raft log purge (suspected) | #372 |
| I-NG29 binding selection (no RDMA binding exists) | #369 |
| D1 treatment of shredded tenants' deltas; `Undecryptable` advancing (analyst) | #368 |

Next: step 0 (two more green Tier 2 runs, one Tier 3), then step 7.

### Step 6: Raft is mTLS (2026-12-16, #339)

With TLS configured, the storage node installs one Raft TLS config at
start (`runtime.rs::install_raft_tls` → `kiseki-raft::install_cluster_tls`).
Every Raft client and the listener use it unless given their own (the
keyserver keeps its role). Both halves require `spiffe://cluster/fabric/<id>`
and the server applies the CRL. Checks: new scenario "The Raft port speaks
only mTLS with storage-node certificates", red before (plaintext port: no
handshake), green after; mutant without the role check killed;
authentication 4/4, key-management 12/12, native-gateway 29/29,
pnfs-rfc8435 32/32, multi-node-raft 55/55.

### Step 6: the hydrator model follows I-CP6 and gains the base install (2026-12-16, Lean)

`verification/protocols/HydratorCompactionGap.lean`:
- `permanentSkips` is replaced by `stalled`. A transient error raises it
  once the retry budget is spent and never moves the state
  (`transient_error_alarms_and_never_advances`, replacing
  `transient_retry_bounded_and_promotes`). A committed batch clears it.
- New poll result `baseInstalled p base` (ADR-040 §D6.2, owner D1/D3): a
  halted shard installs a base that does not regress it, which clears the
  halt (`base_install_clears_halt`, C5 for this module); a base behind
  the shard is ignored (`base_install_never_regresses`); an unhalted
  shard ignores installs.
- `BridgeHydratorCompactionGap`: `Honest` requires a pulled base to be
  the replay of a log prefix, and `step_preserves_consistent` covers the
  install. So `hydrator_store_I_X3` and `hydrator_views_I_V2` now hold
  for traces that contain installs.

Figures: `REPLAY_DECLS` 146 entries (81 protocol, 11 theorem, 54 bridge);
claimed coverage 155 of 218 (`I-CP6` claimed again); attribution 169
claims supported, 0 unsupported. The INDEX's `grep ^theorem` figure was
515 and is 550; it had drifted before this change. Updated in `CLAUDE.md`,
INDEX, `verification/README.md` and `formal-verification.md`.

### Step 6: #339, the gRPC listeners check the CRL (2026-12-16)

tonic's `ServerTlsConfig` takes no CRL, so the data-path and advisory
gRPC listeners now accept TLS themselves: `kiseki-server/src/grpc_tls.rs`
runs a `tokio_rustls` acceptor over the config `listener_tls` builds (with
the CRL, ALPN `h2`, handshakes on their own tasks, a 10 s handshake
timeout, `TCP_NODELAY`) and feeds `serve_with_incoming_shutdown`. tonic
implements `Connected` for that stream, so handlers still get
`TlsConnectInfo<TcpConnectInfo>` and the peer certificates.

Checks run:
- The revocation scenario now probes S3, data-path gRPC and advisory gRPC
  (HTTP/2 preface plus SETTINGS under ALPN `h2`). Red before: the data-path
  gRPC listener answered the revoked certificate. Green after, 17/17 steps.
- The features that use the shared mTLS clusters, with slow scenarios:
  authentication 3/3, native-gateway 29/29 (its SAN interceptor reads the
  peer certificate), pnfs-rfc8435 32/32, multi-node-raft 55/55.
- Mutant: the acceptor built from a config without the CRL. Killed (the
  data-path gRPC step failed; S3 still refused).

Still open in #339: TLS on the Raft listener and the advisory TCP stream,
TLS on the native TCP-framed binding, and the CRL on the keyserver's gRPC
listener. I-Auth1 stays UNBUILT.

### Step 6: #368, ADR-040 follows I-CP6 (2026-12-16)

ADR-040 rev 5 amends §D5.1 and the I-CP6 restatement: past the transient
retry budget the hydrator alarms and keeps retrying; it no longer advances
past the delta. The metric table drops `exhausted_retries`, and the unused
constant for that label is removed from `kiseki-composition`. Checks:
`adr-mirror` and `adr-impl-refs` OK; `kiseki-composition` 133 tests pass.

Owed, and not mine to settle: the audited operator action for a
dependency that never arrives (architect) and whether that delta becomes
D1's identity case (analyst). Until then such a delta stalls its shard's
hydrator. #368 and the escalation stay open for these.

### Step 6: #369, I-NG29 holds only vacuously (2026-12-16)

Checked in code, nothing run. No RDMA native binding exists on either side:
- the server logs "ibverbs native binding probed but listener not yet
  implemented (ADR-042 phase 9)", and the same for libfabric (phase 10),
  and spawns no listener (`runtime.rs`);
- the client's connection pool returns `UnsupportedBinding` for both
  (`kiseki-client/src/native/connection_pool.rs`), pinned by the unit test
  `unsupported_binding_returns_error_without_caching`;
- `kiseki_client::transport_select::TransportSelector` picks by latency
  alone and has no production caller.

So no RDMA binding carries tenant data, sealed or plaintext, and I-NG29
holds because there is nothing for it to constrain. The owed work moves
with ADR-042 phases 9 and 10: binding selection must take the crypto
boundary as an input, and a ServerOnly namespace with RDMA available must
read over an encrypted binding (or be refused), with a test and a mutant.
#369 stays open as that gate.

### Owner direction, 2026-12-16 (evening)

- **Re-scoped (owner, later the same evening).** Step 6 had grown into
  open-ended feature work while the obligation table barely moved (45
  lemmas: 28 UNBUILT, 16 WIRED, 1 ENFORCED). Decision: build Raft mTLS
  (the Raft listener has no TLS, so revocation elsewhere protects doors
  next to an open one), then stop building. Everything else left in step 6
  (§D6.2, the keyserver CRL, advisory-stream and native TCP-framed TLS,
  #371, #372) is marked UNBUILT with its issue, which the plan's own exit
  allows. Then step 7 and the merge. The §D6.2 red-scenario scaffolding is
  in `git stash`, never run.
- **The whole Phase 24 plan (steps 0-7) lands before the next release.**
  Nothing in it is deferred past the release, including the §D6.2 base
  transfer, #371 and the rest of #339.
- **§D6.2 is built in this phase.** Step 6 already lists the ADR-040
  §D6.2 base transfer (#370); the question put to the owner (stop pruning
  or accept the violation) was only about the interim, and is withdrawn.
  A read-only scoping of what exists and what is missing is delegated.
- **The permanent hydrator stall is investigated before any operator
  action is designed** (#368): can an acknowledged delta's dependency
  never arrive, in the model or only through a defect? Delegated, read-only.
- Tier 2 runs 14 and 15, status comments on the step 6 issues, and the
  rest of #339 (gRPC CRL, Raft TLS) were approved.
- `bdd.yml` has `concurrency: slow-<ref>` with `cancel-in-progress`, so
  two dispatches on one ref cancel the first: 49876805575 was cancelled
  that way. **Run 14 is 49876829516** (`79e886a4`); run 15 is dispatched
  only after it finishes.
- **Stall investigated (#368).** In the model no dependency fails to
  arrive; `apply` has no precondition. In code, the permanent case is a
  defect: a namespace registered on the gateway's fallback path (provisioner
  failed) lives only in memory and is lost on a follower restart. Filed as
  **#371** (step 6). So no D1 change and no operator skip for namespaces.
  For permanent tenant-key loss (F7) the operator action is the existing
  audited crypto-shred. Open for the analyst: D1's treatment of a shredded
  tenant's deltas, and `Undecryptable` advancing (both recorded in the
  escalation).

### Step 6: §D6.2 scoped (2026-12-16, delegated read, partly re-checked)

**Not built, and pruning runs.** The leader's watermark round prunes every
5 s by default (`raft_shard_store.rs:1329`, re-checked). `ShardSnapshot`
carries deltas and watermarks but no composition base (`state_machine.rs:157`,
re-checked). `CompositionStorage` has no export or install of a per-shard
base, and no way to select one shard's rows: `Composition.shard_id` is the
namespace's shard, not the log shard that wrote the row.

What actually breaks:
- **A lagging voter is safe.** The boundary is the minimum over every
  voter's reported position, and a round with a silent voter is skipped.
- **A newly joined replica cannot happen in production.** `add_learner` and
  `change_membership` have no production caller (re-checked: only the trait
  and tests).
- **The reachable failure is a node that lost its composition store**
  (disk loss, the §D6.3 wipe SOP, CompositionMeta on its own tier). Its
  hydrator starts at 0, sees a gap, and halts. Nothing clears the halt. The
  node answers 503 and freezes pruning for the shard. No scenario covers it.
- **Suspected, inferred only:** a node restarted after openraft purged its
  Raft log may fail to start the shard, because the in-memory state machine
  has no snapshot to offer (`get_current_snapshot` returns `None`; openraft
  then refuses to re-apply). Filed as #372 with a red test owed.

Build plan (about 1,900 lines, 8-9 commits):
1. Red scenario: a replica whose composition store is wiped after pruning
   rebuilds it. It must assert pruning happened (boundary > 1), or it
   passes vacuously.
2. Per-shard row attribution in the composition store.
3. `export_shard_base` / `install_shard_base`, one atomic batch.
4. Hydrator re-seed after an install.
5. Transport (depends on decision D1 below).
6. Gap evidence triggers the re-bootstrap; 503 meanwhile (I-CP5b).
7. Green; add the Raft-purge restart case.
8. `cluster_chunk_state` and `pending_chunk_decrements` in the snapshot
   (#220/#241).
9. Docs and records.

**Owner decisions needed:**
- **D1, trigger and channel.** ADR-040 §D6.2 ties the install to the Raft
  snapshot commit. That never fires for the reachable failure (Raft intact,
  composition store lost), while `theorem.md` C5 requires recovery for any
  consumer behind `b`. So the ADR is narrower than the spec. Options:
  in-snapshot (the ADR's letter, capped by the 128 MiB single frame, #220),
  or a hydrator-triggered paged pull over the Raft aux channel (covers C5;
  the ADR's atomicity sentence is amended to "atomic with the hydrator's
  `last_applied`").
- **D4, schema.** Per-shard attribution changes the store's layout. Under the
  #332 no-migration rule, existing rows are wiped and refused?
- **Decided (owner, 2026-12-16): D1 = hydrator pull.** A halted hydrator
  that sees a gap pulls its shard's base, paged, from a caught-up voter
  over the Raft aux channel. ADR-040 gets an amendment (the earlier ADR
  is amended, not replaced): the install is atomic with the hydrator's
  `last_applied`, not with the Raft snapshot commit, because C5 is the
  spec and the snapshot path never fires for the reachable failure.
  **D4 = wipe and refuse**, the #332 rule: a composition store in the old
  layout is refused at open.
- **Lean consequences (checked 2026-12-16, owner asked).** The theorem does
  not change: `I_L4` requires only `transferable = true` of the base, so
  the channel is invisible to it. The protocol module
  `verification/protocols/HydratorCompactionGap.lean` does change:
  - its `transientError` branch still follows the pre-G35c text
    ("promotes to permanent skip and resets the counter"). It never moved
    `lastAppliedSeq`, so no proof was wrong, but the model is not I-CP6 as
    amended. It is updated to retry and alarm;
  - it says a halted shard "remains halted until operator rebuild". D1 adds
    a base-install transition. It is modelled and proven before the code
    (installing an honest base `(κ_p, p)` keeps `Consistent` and clears
    the halt, which is C5 for this module), and the
    `BridgeHydratorCompactionGap` bridge is extended to it.
  - If the analyst decides D1's treatment of a shredded tenant's deltas
    (escalation, #368), `TheoremModel`'s `apply`/`α_cs` changes too.
    Not decided.
- Smaller, decided by the implementer unless the owner objects: ship
  `(κ_p, p)` with `p ≥ b`, which equals `κ_b` under (T)'s compaction line;
  install only on gap evidence and never regress; inline payloads below `b`
  come from chunk repair (to be checked).

### Step 0: #361's in-band port holder identified (2026-12-16)

#361 left the in-band port holder unidentified. It is the server itself.
`kiseki-server` binds its TCP-framed fabric listener on
`0.0.0.0:(data_port + 50)` (`runtime.rs`, `fabric_tcp_port_offset`). That
port lies in the harness's reservation band (20000–32700) but no
reservation covered it. The monotonic cursor moves 7 ports per
reservation, so it reaches a node's `data_port + 50` about seven
reservations later:
- if that node has already bound it, the probe skips it (#361's skipped
  23141 and 23142);
- if the node is still booting, the probe finds it free and hands it to
  another node's listener, and whichever binds second exits with
  `EADDRINUSE`.

The issue's check "no derived listener port (`port() + n`)" missed this
because the offset is added to a `u16`, not to `port()`. Run 12's failed
NFS port 29005 fits as 28955 + 50, but the CI log shows output only for
failing nodes, so no log confirms that a node held 28955.

Fix (test-side; the server is unchanged):
- `PortReservation` moved to `tests/steps/ports.rs` (dependency-free).
- It now holds the data port's fabric port as an 8th listener, and never
  hands out any port that is a node's fabric port.
- New test target `tests/ports.rs`, run in Tier 1 (`make test-fast` and
  `ci.yml`'s acceptance step). The first two tests were red against the
  old allocator ("port 30118 is node 30068's fabric listener and was also
  handed out"; the fabric port was not held), and pass now.

The first version of the fix made things worse, and a second defect
surfaced: two `make` runs each failed one smoke scenario, after 31 clean
`make` logs. With harness logs on, 5 or 6 of 50 single-node servers died
on their data-port bind (`server error error=transport error`); with the
fix disabled, 0 of 50. The cause: each reservation started 7 ports past
the previous one's *start* (`fetch_add(7)`), so a reservation that skipped
a port spanned 8 and the next one began on its last port, which was
released but not yet bound (single-node servers bind their data port about
6 s after release). Skipping fabric ports made every reservation skip one.
The old allocator had the same flaw whenever a probe hit a busy port. The
cursor now resumes where the previous reservation ended, under a lock.
`released_reservations_never_share_a_port` was red against the
fixed-stride cursor ("port 24744 handed out to reservation 3 and again
to 4") and passes now.

Measured after both fixes:
- Tier 1 BDD: 252/252, and 0 of 51 servers died or failed a bind.
- `multi-node-raft.feature` with slow tests: 55/55. The only
  `EADDRINUSE` lines are the fixed advisory-stream (9102) and native
  TCP (9103) ports every node tries, which are outside the band and not
  fatal (noted in #361).

Not done: the issue's second owed item. A singleton cluster that fails to
boot is still not retried, so one failure still fails every scenario on
it. Tier 2 has not run on this fix.

### Step 6: #332 scoped; prerequisites unbuilt (2026-12-16)

ADR-003 Rev 2, ADR-044 rev 3 and ADR-028 settle the design. Reading the
code found that #332 rests on parts that do not exist:
- **No tenant KEK on the data path.** The gateway holds none;
  `TenantKmsProvider` has no production caller (#346). ADR-028 §6 puts
  Internal-mode tenant KEKs in a Raft group **separate** from the system
  master keys, an independent compromise domain. No such store exists.
- **No tenant root** (ADR-044 rev 3, #110): the dedup key still derives
  from the system master key (`tenant_dedup_key` in `runtime.rs`).
- **Chunk references carry no secret.** `Composition.chunks` is
  `Vec<ChunkId>`; the wrapped secret must travel through deltas, Raft,
  the hydrator, ADR-040's composition store, views and readers.
- **Delta payloads are not encrypted.** `DeltaPayload.ciphertext` holds
  plaintext encodings (`encode_composition_create_payload`), so I-K3 is
  unbuilt as well.
Owner asked how tenant KEKs reach the data path and what #332 includes.
- **Owner decision (2026-12-16):** tenant KEKs in a second Raft group in
  `kiseki-keyserver` (ADR-028 §6 amended: not an independent compromise
  domain; external providers are), chunks and deltas in one programme, no
  migration. Six phases in the #332 escalation.
- **#332 phases 1-3 implemented (2026-12-16):** tenant key group (`5b7ef939`), Rev 2 derivation and object-secret wrap (`6dafa138`, `ed27b8d6`), `ChunkRef` carrying the wrapped secret (phase 3). Records in the #332 escalation.
- **Owner decision (2026-12-16): phases 3-5 land as one unit.** Until phase 5 the writers store chunk references without a secret and nothing refuses them. Deferred inside this set only: no merge to `main`, and no Tier 2 run counted as #332 evidence, until phase 5 refuses a missing secret on write and read.
- **Phase 5 done (2026-12-16); the 3-5 deferral is closed.** Delta payloads are sealed by every server writer (`SealedLog`, plus `SealedForwarder` for follower-to-leader forwards) and opened by every hydrator. Chunks are sealed under Rev 2 with the wrapped secret on each `ChunkRef`. Tenant keys come from the keyserver through a cache bounded by I-K15. A missing secret, an unsealed payload or a missing key source is refused. Details, findings and the open items (decrypt-cache window, rewrap worker, cross-tenant opt-in) are in `specs/escalations/2026-12-15-tenant-kek-wraps-no-secret.md`. Phase 6 (harness, scenario, obligation rows, Tier 2) remains before merge.
- **Phase 6 local work done (2026-12-16); Tier 2 not run.** Local checks:
  - `make` green: 2,791 + 120 tests, 252 smoke scenarios.
  - The new `@lemma:I-K4` scenario passed alone.
  - `verification/run-mutant.sh` killed I-K1, I-K2 and I-K4, each by its lemma's own assertion.

  What landed:
  - **Decrypt cache.** Plaintext entries expire with their tenant key entry, closing the shred window.
  - **`@lemma:I-K4` scenario.** A running node whose keyserver is gone keeps its master key, yet refuses a GET once its tenant keys expire.
  - **Obligation rows.**
    - I-K4 UNBUILT → WIRED.
    - I-K1 and I-K2: their mutants had mutated `seal_envelope`, which the gateway no longer calls, so they would have survived nothing. Rewritten against `seal_object` and re-run.
    - `I-K4.patch` is now the gateway Rev 1 revert, which the scenario kills; the derivation mutant moved to `I-K4-derivation.patch`.
    - I-K10's single-tenant caveat is gone.
    - I-K3's family row carries its evidence.
    - I-T3 stays UNBUILT against **#364**: one process holds every tenant's KEK. That needs an architect decision.
  - **New issue #363.** `kiseki-admin keys shred` never reaches `ShredTenantKeys`.
  - **Docs.** `docs/admin/key-management.md` and `docs/api/environment.md` updated.

  Before merge: a Tier 2 run (push plus `bdd.yml` dispatch, owner approval needed).
- **Owner decision (2026-12-16): GH #358 is an explicit step 6 item**, scheduled after #332 phase 6. It does not block #332's merge: a missed rotation fails closed, as decided under #109. Under Rev 2 it grew: a node holds one master-key epoch and refuses payloads and chunks sealed under another, and re-encrypting a chunk now needs its secret from the reference, which `rewrap_worker` (no production caller) cannot supply. I-K6 stays UNBUILT until it lands.
- **Owner decision (2026-12-16): #332 phase 4 seals every delta payload (I-K3 as written).** System-authored deltas (namespace-create from the gateway and admin API, migrate-chunk-locations from the slab compactor) are sealed under the tenant KEK like tenant-authored ones; no exemption, no I-K3 amendment. Accepted cost: on a cold KEK cache with the keyserver down, a follower stops hydrating all of that tenant's deltas, placement included. A shredded tenant's deltas are a permanent hydrator skip.

### Phase 24 closed (2026-12-17)

PR #376 merged as `3e1798a0`. Measured on the merge:

- `lemma-obligations`: 45 safety lemmas; 0 UNCHECKED, 28 UNBUILT,
  0 PROVEN-ONLY, 16 WIRED, 1 ENFORCED (`I-A1`); 17 with a tagged scenario.
- Attribution: 155 of 218 claimed, 182 named. Kernel coverage: 119/145.
- #332, #358, #361 and #366 closed, each with its commits and the test
  that falsifies it.
- **`I-L7`'s row is stale.** Its note says delta payloads are stored
  unsealed. Since #332 phase 4 every payload is sealed, and the header's
  routing key is `composition_hash_key(namespace, composition)`, not the
  name. #340 needs a re-check (a scenario and a mutant) before the row
  moves; it stays UNBUILT until then.

## Phase 25 — MVP: the 16 WIRED lemmas ENFORCED (opened 2026-12-17)

**Owner decision (2026-12-17).** The MVP is every lemma that ships today,
proven and tied: the 16 WIRED rows reach ENFORCED. `I-C2` is included,
which reverses its "stops at WIRED". `I-A2` is included: tenant isolation
moves into a verified kernel at the store, so the mutant that bypasses the
kernel is killed. The 28 UNBUILT rows are out of scope and stay with their
issues.

Gaps, measured from the gate on 2026-12-17:

| Missing | Lemmas |
|---|---|
| Anneal unit and bridge | `I-X3`, `I-L1`, `I-L2`, `I-L3`, `I-L5`, `I-L15`, `I-CS1`, `I-K1`, `I-K2`, `I-K4`, `I-K10` |
| unit, bridge and scenario | `I-K21` |
| bridge | `I-K6` |
| nothing in the columns; held back | `I-L4` (note predates its scenario), `I-C2` (owner stop), `I-A2` (bypass mutant survived) |

### Rules

Phase 24's rules 2–8 apply. In addition:

1. **The unit verifies the decision at the enforcement point.** If the
   point is not Anneal-checkable (I/O, async, Raft), extract the pure
   decision into a `*_kernel.rs` function, verify that, and make the point
   call it with its result used. Red test first (rule 4). A kernel the
   point does not call is not progress.
2. **A bridge proves the unit's spec implies the lemma.** A spec weaker
   than the lemma is a finding: strengthen the spec and re-prove, or record
   it. Never weaken the lemma.
3. **When no pure decision exists** (the lemma is a property of a protocol,
   not of one function), record it in the row and escalate; do not claim a
   unit that decides something else.
4. Every promotion re-runs its mutant against the new kernel call.

### Order

1. `I-L4`: check whether its row already meets ENFORCED.
2. Crypto: `I-K10`, `I-K1`, `I-K2`, `I-K4`, then `I-K6`, `I-K21`.
3. Log: `I-L3`, `I-L1`, `I-X3`, `I-L2`, `I-L5`, `I-CS1`, `I-L15`.
4. `I-C2`, `I-A2`.

**Exit:** `lemma-obligations` reports 17 ENFORCED; `make verify-lean`
green; a green Tier 2 run on the branch before merge.

### Step 1: `I-L4` is not ready (2026-12-17)

Read from its row and `crates/kiseki-log/src/watermark.rs`. Every column is
filled, but two things hold it back:

- **The kernel is not the decision.** `is_delta_gc_eligible`
  (`inplace_log_shard_kernel`) has no production caller. The shipped rule
  is `ConsumerWatermarks::gc_boundary`, a minimum over the registered
  consumers (`watermark.rs:55`). The killed mutant mutates that minimum,
  not the kernel.
- **The bridge is partial.** `bridge_I_L4_retention` gives three of
  `I_L4`'s five conjuncts (views, live pins, audit), conditionally. Quorum
  and a transferable base come from no kernel.

Owed: `gc_boundary` (or the prune path that reads it) calls a verified
kernel and uses its result; the bridge covers the remaining two conjuncts,
or the row records which unit or protocol module gives them. The phase
24 note "stops at WIRED: the kernel is a one-line minimum" is superseded by
the Phase 25 scope.

### Step 2: the 16 surveyed; scope narrowed to 7 (2026-12-17)

Three read-only surveys (one per group), with each central claim re-read
before use. The 16 WIRED rows split three ways:

| Group | Lemmas | Why |
|---|---|---|
| Decision to extract | `I-K10`, `I-K6`, `I-X3`, `I-L5`, `I-CS1`, `I-C2`, `I-A2` | a pure branch at the enforcement point |
| No decision exists | `I-K1`, `I-K2`, `I-K4`, `I-K21`, `I-L1`, `I-L2`, `I-L3`, `I-L15` | types and data flow (`seal_object` has no branch) or Raft itself; their proofs are protocol bridges, not bound to code |
| Misrated | `I-L4` | its Lean statement requires a transferable base; shipped pruning has none (#370), so it is violated |

**Owner decision (2026-12-17): the 8 no-decision rows stay WIRED**, each
row recording why no kernel exists. No new verdict. Exit becomes **8
ENFORCED** (the 7 plus `I-A1`).

Fixed under the rules, no decision needed:

- **`I-L4` WIRED → UNBUILT** against #370. The docstring of `I_L4` says
  pruning that leaves the base non-transferable violates it.
- **`I_A2` is weaker than its invariant.** The Lean states completeness
  (every tenant record is in the export); `invariants.md` says *filtered
  to* the tenant's events, which is isolation too. Strengthen the lemma (a
  G-entry in `theorem-gaps.md`). The current scenario and mutant test
  isolation only; a completeness mutant (drop own-tenant events) is owed.
- **`KISEKI_MIN_ACKS` accepts any value ≥ 1** (`raft_shard_store.rs:215`),
  so an intent ack need not reach a majority, against `I-CS1` / `I-L2`.
  Red test, then refuse a value below the shard's majority.
- **Gate:** `lemma-obligations.py` checks only that a bridge is in
  `REPLAY_DECLS`, not that it is about the row's unit. ENFORCED now
  requires the bridge to import the unit's restated predicate (the
  `kernel-bridge-sync` link).
- Also seen: a stale TODO at `runtime.rs:3423` ("fixed key", pre-#109).

### Plan for the 7

Kernels are `pub const fn` over scalars with if/else, as every existing
unit is (no slices, loops, `Option` or tuples). Bridges are conditional,
like `bridge_I_L4_retention`; each states its caller hypotheses.

| Lemma | Kernel (unit) | Call site | Bridge gives | Mutant |
|---|---|---|---|---|
| `I-K10` | `chunk_id_form(policy, has_key) -> u8` (`key_epoch_dedup`) | `chunk_id.rs:121` | ID form follows the keyed flag | new: flip the form |
| `I-K6` | `epoch_kept(epoch, current, retained) -> bool` (`key_epoch_dedup`) | `master_keys.rs:63` | kept ⊇ retained ∪ current, given the keyserver retains every live epoch | re-run `I-K6.patch` |
| `I-L5` | `quorum_met`, `ec_required_acks` (new, chunk-cluster) | `lib.rs:417,887,896` | ack only at quorum, given durable ⇔ gate Ok | re-run |
| `I-CS1` | `intent_quorum_met(local, peer, min) -> bool` (`log_shard`) | `intent_fan_coalescer.rs` four sites | the `minAcks ≤ |q|` half of `ackOk` | new: ignore the kernel |
| `I-X3` | `min_u64`, `watermark_should_advance` (`log_shard`) | `raft_shard_store.rs:1413` | b ≤ every voter position, forward only; spec weaker than `cstore = κ`, recorded | re-aim at the kernel |
| `I-C2` | `refcount_release_tombstones(rc, was) -> bool` (`log_shard`) | `state_machine.rs:756,1118` | composed with `BridgeChunkRefcountConvergence`; scrub and local sweep must be shown rowless-only or get a kernel | re-run |
| `I-A2` | none new: `query` filters by `include_in_tenant_export` | `store.rs:153` | export = kernel filter, then truncate | rewrite against the kernel call |

Order: `I-L4` regrade and the gate fix; then `I-K10`, `I-K6` (smallest,
existing unit); `I-CS1` with the `min_acks` fix; `I-L5`; `I-X3`;
`I-C2`; `I-A2` with the lemma strengthening. One commit per lemma;
`make` and `make verify-lean` each time.

### Step 3: landed so far (2026-12-17)

- `I-K10`, `I-K6`: ENFORCED (kernels `chunk_id_keyed`, `master_epoch_kept`;
  mutants killed, 1 and 2 scenarios).
- `I-CS1`: kernel `intent_quorum_met(durable, min_acks, voters)` decides all
  four ack sites in `flush_batch`. It needs `min_acks` **and** a strict
  majority of the voters, so the `KISEKI_MIN_ACKS` defect is fixed by the
  kernel (red test `minority_min_acks_still_needs_a_voter_majority`), not by
  refusing the setting; the default of 2 acks at 3 on a 5-voter shard.
  **Decision:** the bridge concludes `I_CS1` with its POSIX read-after-sync
  conjunct as a named hypothesis (no kernel decides it), as `I-K6`'s bridge
  takes the cutover rule. The ack conjunct comes from the kernel's majority
  composed with `bridge_I_CS1_ack`. Counts toward the 8.
- `I-L5`: ENFORCED. Kernel `chunk_write_durable(acks, min_acks, min_fragments)`
  in the placement unit decides every chunk ack gate; mutant killed by D-5.
- `I-X3`: **decision.** The plan's `min_u64` kernel is replaced by
  `watermark_admits(candidate, current, voter_pos)`, checked against every
  voter before a prune is proposed, so safety does not depend on how the
  minimum is computed (a scalar-returning `min` would prove the same thing
  less directly). `bridge_I_X3` proves `b ≤ pos v` for all voters at all
  steps from the kernel and monotone positions, and reaches `cstore = κ_b`
  through a named storage hypothesis (a shard whose voters have applied
  through `b` has composition store `κ_b`): the abstraction map, not a
  kernel fact, recorded in the row as the plan said. The mutant now prunes
  to the most advanced voter **and** drops the kernel check; with the check
  in place, a too-high boundary is refused.
- `I-C2`: ENFORCED. Kernel `chunk_tombstones(refcount)` in the log unit
  decides both tombstone sites in the state machine (decrement, and a row
  created with parked decrements). The row moved from the tenant-policy
  GC kernel, which production never calls, to this unit and
  `bridge_I_C2_kernel`. **Hypothesis recorded:** the orphan scrub deletes
  rowless chunks past its TTL; the proof needs that TTL to outlast the
  window in which a chunk is referenced only by a pending intent. `I-C2b`
  (retention holds) is not decided by this kernel.
- `I-A2`: ENFORCED. `kiseki_audit::in_query_scope` applies the unit's
  kernels to every event on all three local query paths and the peer
  merge (`admin_extra.rs::peer_event_in_scope`), so isolation no longer
  rests on which shard is read. The mutant reads every shard **and** drops
  the filter. The bridge's `hX` covers the unrestricted export (no start
  offset, type filter or limit). **Owed:** a completeness mutant (drop the
  tenant's own events).

### Phase 25 closed (2026-12-17)

Exit met. `lemma-obligations`: 45 safety lemmas, 29 UNBUILT, 8 WIRED,
**8 ENFORCED** (`I-K10`, `I-K6`, `I-CS1`, `I-L5`, `I-X3`, `I-C2`,
`I-A2`, `I-A1`), 17 with a tagged scenario. Each ENFORCED row has a
kernel, a production caller, a bridge restating the unit predicate
(`kernel-bridge-sync`: 21 predicates) and a killed mutant.

Re-derived counts: `REPLAY_DECLS` 152 (81 protocol, 11 theorem, 60
bridge; 17 of the bridges in seven `Bridge*Kernel.lean` files); 159
verified production functions (sum of receipt `selected[]`); kernel
coverage 125/151. Claimed / named coverage unchanged at 155 / 182 of 218.

Stay WIRED, no extractable decision: `I-K1`, `I-K2`, `I-K4`, `I-K21`,
`I-L1`, `I-L2`, `I-L3`, `I-L15`. `I-L4` is UNBUILT against #370.

Carried forward, not done here:
- `I-A2` completeness mutant.
- The bridges are conditional; their caller hypotheses (`I-CS1` POSIX
  conjunct, `I-X3` storage map, `I-C2` scrub TTL, `I-K6` cutover
  rule) are recorded in the row notes and are not proved.
- Stale TODO at `crates/kiseki-server/src/runtime.rs:3422` ("bootstrapped
  with a fixed key"): the data path has fetched its master key from the
  keyserver group since #109; the rotation-monitor wiring it asks for is
  still absent.

**Tier 2 on the PR (2026-12-17, run 50038098565): 379 of 394, 15 failed.**
One cause. The EC 4+2 D-5 in `chunk-storage.feature` killed 3 of 6
nodes and asserted the chunk fabric's `quorum_lost` counter. Its comment
said 3 of 6 "still has quorum"; it does not. Under the `I-CS1` kernel the
intent fan now refuses at 3 of 6 voters (server log: `durable=3 voters=6`),
and the gateway's `try_join!` drops the chunk fan before it counts the loss.
The PUT still failed correctly. The failed step skipped the node restart,
and the 14 other failures were 6-node scenarios that inherited the dead
nodes (`connection refused`). **Decision:** the scenario contradicted
`I-CS1`, so the scenario changes, not the code. It now denies the
incoming chunk fabric on three non-leaders (the 3-node D-5's mechanism)
instead of killing nodes. That leaves the writer 3 of the 4 fragments it
needs while all six voters ack the intent. At 6 voters EC 4+2's fragment
floor equals the voter majority, so killing nodes cannot separate the two.

## Phases 26–29 — the 29 UNBUILT lemmas, by cluster (planned 2026-12-17)

**Owner direction (2026-12-17).** Plan the four clusters of open lemma
issues, close #343 first (done: fixed in `86b232a4`, its scenario green in
Tier 2 on #378, issue closed), then execute from Phase 26 without
supervision. The stop rule is Phase 24 rule 8. A design choice no ADR
settles is not a stop. It is recorded under the phase as **owed**, and
work continues on the steps that do not need it.

Surveys were delegated, read-only, on `af45331d` (2026-12-17), one per
cluster. Their findings are leads, not checks. Each step re-checks its
premise before its red test. Phase 25's rules 1–4 apply to every phase.

Re-homed by the surveys:
- `#340` (I-L7) moves to keys: its premise is stale, because payloads are
  sealed (`SealedLog`, `Rev2DeltaCodec`).
- `I-CC12` (#341) moves to keys.
- `#335` (I-C2b) and `#360` (harness PDEATHSIG) move to lifecycle.
- `#344` is fixed on main (`12d353b2`); close it with its known limit.

### Phase 26 — keys and crypto-shred

Rows: I-K15, I-K6 (cutover hypothesis), I-L7, I-CC12, I-T3; corollary
I-K5 (C2, no row) gets a running shred scenario.

1. **Shred-compliance kernel.** `can_shred_with_compliance` encodes the
   inverse of ADR-010 §3 (escalation 2026-12-15, open). Red test, fix the
   kernel to ADR-010, re-verify, then bridge. Size S–M.
2. **I-K15 → ENFORCED.** `TenantKeyCache` bounds its TTL with its own
   `clamp_ttl` instead of the verified `cache_ttl_valid_secs`, and keeps
   an expired entry resident until the tenant's next access, which breaks
   `bridge_I_K15`'s `hexp`. Red test (an expired entry stays resident),
   route the TTL through the kernel, add an expiry sweep, a mutant, and a
   `@lemma:I-K15` scenario. Size M.
3. **#340, I-L7 → WIRED.** Check that every persisted append is sealed
   (`merge.rs`, bootstrap and namespace deltas). Scenario reads a
   persisted delta and asserts sealed bytes; mutant drops `SealedLog`.
   No decision kernel. Size S–M.
4. **#359.** A follower forwards `RotateSystemKey`; zeroize the
   `FetchMasterKey` buffer. Size S.
5. **#365 → discharges I-K6's cutover hypothesis.** Rev 2 re-seal pass;
   `rewrap_ready_for_atomic_switch` gates epoch retirement; strengthen
   `bridge_I_K6`; mutant cuts over early. Size L.
6. **#363, #367** (shred and rotate operator paths, both audited). Owed:
   **D26a**, who may shred or rotate at the keyserver: a new operator
   certificate role; a storage-node relay behind the admin token; or a
   dedicated shred role.
7. **I-CC12.** Needs a key-health channel to clients (none in the proto).
   Kernel exists. Size L. After step 6.
8. **#362, #364, #345 → #346.** Owed:
   - **D26b**, #362 erasure: tenant-group sealed snapshots plus log purge;
     overwrite-in-place key slots; or HSM (#347, which stays out of scope).
   - **D26c**, #364 tenant isolation in the gateway: per-tenant processes;
     unwrap-only external KMS; or an amendment.
   - **D26d**, whether external KMS (#345/#346) is in this phase.

Exit: I-K15 ENFORCED; the I-K6 hypothesis discharged; the escalation
closed; I-L7 WIRED; shred scenario running; I-T3 and I-CC12 UNBUILT
against their issues unless D26a–c land.

### Phase 27 — read path and views

Rows: I-V1 (T); I-V2, I-V3, I-V5, I-CS2, I-K9 (R); I-V4 (I). All UNBUILT.

Survey findings to re-check first:
- `MemGateway::read` gates on every view, not the namespace's.
- `last_advanced_ms` moves only with the watermark, and a partial batch
  stamps now while behind. That breaks `bridge_I_CS2`'s `hserve`, so it
  is a safety defect.
- The only view tracks the bootstrap shard.
- `last_written_seq` is never written.
- The multi-shard minimum keeps the first shard's value.

Owed:
- **D27a** (architect), what the view is on the shipped read path:
  - (a) the composition store plus per-shard hydrator, with the
    hydrator's applied position as watermark (recommended; the architect
    must state the store is `viewAt w` for I-V2);
  - (b) reads through `kiseki-view` (XL, perf risk).
- **D27b** (owner), how BoundedStaleness is configured.
- **D27c**, I-V3's cross-node scope.
- **D27d**, where pins live relative to deterministic prune and GC.

Sub-phases, assuming D27a(a):
- 27b: the multi-shard minimum, then the I-V2 overlay gate (kernel
  `overlay_row_visible`). Lands with 27c, or accepts ADR-047 §6's
  window.
- 27c: I-V5 perspective sequence (proto change). L.
- 27a: I-CS2 and I-K9, needing D27b. M.
- 27d: I-V3. M.
- I-V1 and I-V4 go to a later phase. XL.

Exit: I-V2, I-V5, I-CS2, I-K9 ENFORCED; I-V3 ENFORCED or WIRED; I-V4
UNBUILT with D27d recorded.

### Phase 28 — lifecycle and Raft robustness

**28a, robustness** (no decision needed unless marked):
1. Close #344.
2. #374 items 2, 3, 1, 6, then 4, with `split_admits` as an I-L17
   kernel.
3. #373: deterministic apply (leader-proposed time, no env in apply),
   complete snapshots, then item 4 (KEK rotation admission kernel).
4. #372 red test (small snapshot interval plus restart). Owed **D28a**:
   persist the shard snapshot, or `SnapshotPolicy::Never`.
5. #371. Owed **D28b** (ADR-040 §D11): persist namespaces in the
   hydration batch; drop the lookup; or refuse CreateBucket. #371
   falsifies I-X3's storage hypothesis on followers, so the I-X3 row
   records it until fixed.
6. I-C2 edges from the #343 escalation: cross-tenant, multipart, revive
   after `DeleteFragment` (a safety race), overwrite leak.
7. #335, I-C2b (kernel exists; ADR-051 rev 2 decides placement; adversary
   gate 1 owed).
8. #360.

**28b, base and topology** (XL):
1. **D28c**, the #370 interim: disable GC until §D6.2; record acceptance
   of the I-L4 violation; or build first.
2. The ADR-040 D1 amendment (ADR-040 §D6.3 also misstates that compaction
   is off).
3. §D6.2 build.
4. #338 split atomicity.
5. #342 (production membership adapter).
6. #338 merge.

Exit: 28a red tests green; I-C2's edges closed or recorded; I-C2b
ENFORCED; I-L4 ENFORCED at the end of 28b; I-L17 and I-N3 at least WIRED.

### Phase 29 — audit and transport

1. **#339 remainder, I-Auth1 → WIRED.** TLS on the advisory stream and
   on `TcpFramedListener`; a CRL on the keyserver's gRPC listener (shared
   acceptor; `arch-check` must allow it); per-listener fallback mutants;
   CRL reload. Size M.
2. **#336, clause (A).** No decision kernel: `Recorded` is data flow, so
   rows reach WIRED, except I-A7's windowed aggregate. Owed:
   - **D29a**, durable sink: the ADR-009 Raft audit group (XL); or the
     node-local `PersistentAuditStore` as an interim, recorded against
     I-A1's quorum conjunct.
   - **D29b**, I-NG7 per-op data-plane audit cost.
   - **D29c**, adversary gate 1 for ADR-057.

   Then one class at a time: I-A6, I-D2, I-T4c, I-A7 rotation, I-N6,
   I-NG23, I-WA8, I-NG7.
3. #369 stays UNBUILT until an RDMA listener exists (ADR-042 phases
   9/10). #341's I-WA5 stays UNBUILT unless **D29d** builds telemetry.

Exit: I-Auth1 and the (A) rows at least WIRED, each with a
`@lemma` scenario and a killed mutant.

### Order across phases

26 (steps 1–5 first) → 28a → 29 step 1 → 27 → 29 step 2 → 28b. The owed
decisions are collected here so the owner can answer them together:
D26a–f, D27a–d, D28a–l, D29a–f. Decided so far: D26a, D26b, D26c, D28a, D28c, D28e (interim), D28g, D28k (drain evacuates chunks), D29b and D29f; D28h deferred as future work (2026-12-16 to 2026-12-18).

### Phase 26 step 1: shred-compliance kernel fixed (2026-12-17)

- Red first: `retention_tag_without_hold_shreds_with_override` failed on
  the old two-argument kernel.
- `can_shred_with_compliance(retention_implied, hold_active,
  force_override)` now encodes ADR-010 §3–4. `SatisfiesIK5ShredCompliance`
  is restated to match, and the key-epoch unit is re-proved (`propext`
  only, 0 sorry).
- **Decision:** HIPAA, GDPR and revFADP imply retention (ADR-010's
  mapping table). Residency and tenant-defined tags do not.
- Still test-only. The production caller waits for the shred operator
  path (step 6, D26a). The escalation stays open on that item only, and
  I-C2b's row still does not cite this unit.

### Phase 26 step 2: I-K15 ENFORCED (2026-12-17)

- Re-checked the survey: the gateway's `TenantKeyCache` bounded its TTL
  with its own clamp, and dropped an expired entry only on the tenant's
  next access. Red test: `an_idle_entry_leaves_memory_at_its_ttl`.
- Fix: `admitted_ttl` uses the configured TTL only when
  `cache_ttl_valid_secs` admits it. Each entry expires on a timer at its
  TTL.
- Scenario `@lemma:I-K15`: shred the bootstrap tenant at a running
  keyserver. Reads are refused within 10 s at a 5 s TTL. The mutant
  (a day-long TTL, no kernel) is killed.
- The bridge is unchanged; its `hexp` stays a named hypothesis, recorded
  in the row.
- Added a keyserver client `shred_tenant_keys`, used by the scenario. The
  operator path (#363) is not wired to it.
- Gate: 28 UNBUILT, 8 WIRED, 9 ENFORCED.

### Phase 26 step 3: I-L7 found broken elsewhere; D26e owed (2026-12-17)

- #340's premise is stale: delta payloads are sealed. The new scenario
  shows the object name in plaintext in `composition-meta/0.jnl`. The
  hydrator opens each payload and the composition store persists names
  in the clear. D12 declassifies only their length, so this falsifies
  I-L7.
- **D26e** (architect) is owed: seal composition-store values per tenant;
  key lookups by a keyed hash and seal names; or amend I-L7's scope (needs
  an analyst G-entry). See escalation
  `2026-12-17-composition-store-holds-names-in-plaintext.md`.
- The scenario is kept as the failing test (`@deferred-feature`). I-L7
  stays UNBUILT.
- Also recorded there: the log gRPC `AppendDelta` stores unchecked
  payloads.

### Phase 26 step 4: #359 folded into step 6 (2026-12-17)

- **Forwarding.** The keyserver's pattern for leader-only writes is
  client-side: `ensure_tenant_keys` tries each address until the leader
  answers. `RotateSystemKey`'s only operator caller is the path #367
  builds, which is blocked on D26a. It gets the same client loop there.
- **Zeroizing.** The response `Vec` passes to tonic. Zeroizing it needs
  a custom codec on `KeyManagerService`, and tonic's encode buffer would
  still hold the bytes, so this removes one copy, not all. It is M for a
  partial result, and I-K8 is a refinement, so it moves to step 6 too.

### Phase 26 step 5: #365 needs D26f; Phase 26 paused (2026-12-17)

- No command retires a system epoch (`KeyCommand` has no delete; I-K21's
  row), so I-K6's cutover hypothesis is never exercised on the shipped
  path. Nothing is broken today.
- #365 is the feature that would retire one: re-seal every chunk under
  the old epoch, which changes its ciphertext and so every EC fragment;
  handle delta payloads; then cut over.
- **D26f** (architect) is owed:
  - how the pass runs cluster-wide (leader-driven per shard, or per node
    over its fragments);
  - for delta payloads, re-seal them, or require log retention to outlive
    the epoch;
  - where the "nothing left under epoch e" check reads from.
  The verified `rewrap_ready_for_atomic_switch` is the gate once that is
  decided.
- Phase 26 stops here, with steps 6–8 waiting on D26a–f. Steps 1–2 landed
  (escalation kernel fixed, I-K15 ENFORCED), and steps 3–4 were recorded.
  Next is Phase 28a.

### Phase 28a steps 1–2: #344 closed; #374 items 1, 2, 3, 6 fixed (2026-12-17)

- Step 1: #344 closed. Its fix, `12d353b2`, is on `main`. Known limit:
  no test pins the order.
- Step 2, `a88f4db3`. Each item has a unit test that was red before:
  - item 2: the hydrator counts as halted only once the durable halt
    write succeeds, and retries on the next poll otherwise;
  - item 3: `hydrator_stalled` is 1 while any shard is stalled or
    halted (`CompositionMetrics::set_shard_stalled`);
  - item 1: a failed multipart create reopens the upload; the gateway
    retires a completed upload (`retire_multipart`);
  - item 6: `repair_one_chunk` errors on a chunk it did not restore;
    TriggerScrub records a panicked scrub as Failed.
- Not done in step 2: item 4 (split rollback and admission) is next;
  items 5 and 7 are not in the 28a plan and stay open on #374.
- Checks: `make` passed (2813 + 122). No BDD or Tier 2 run.

### Phase 28a step 2 (item 4) and step 3: split admission; #373 items 1, 2, 4 (2026-12-17)

- #374 item 4, `c84d313a` and `18507de6`:
  - new kernel `split_admits` (body 8 of `inplace_log_shard_kernel`;
    `[propext]`, 0 sorry): a split starts only on a Healthy shard;
  - both stores call it through `ShardState::admit_split`;
  - a failed Raft-path split restores the source's state and range.
    The rollback has no fault-injection test.
  - I-L17 stays UNBUILT: the map change is still not atomic (#338).
- #373, `ded2fda7`, each with a test that is red without the fix:
  - item 1: the log SM's dedup window uses the intents' committer HLC
    and fixed caps, not the apply-time wall clock or per-node env;
  - item 2: log snapshots carry range, state and config, appended
    after the postcard image so old and new images both decode;
  - item 4: `RotateTenantKek` admits only the next epoch of a known
    tenant, by the verified `next_rotated_epoch`. A refused rotation
    answers `RotationRefused`.
- Not done:
  - #373 item 3 (the control SM writes wall-clock times in apply):
    the two fields have no production reader, and the fix needs a
    leader-proposed time in the command, a wire change. Item 5 is
    latent. Both stay open on #373.
  - #374 items 5 and 7 stay open.
- Figures: 160 live verified functions (one added), kernel coverage
  126/152.
- Checks: `make verify-lean` passed (152 declarations, 0 sorryAx,
  24/24 receipts); `make` passed (2819 + 122). No BDD or Tier 2 run.


### Phase 28a step 4: #372 reproduced; D28a owed, now urgent (2026-12-17)

- `57932692`: a single-node shard with `KISEKI_RAFT_SNAPSHOT_LOGS=10`,
  2,000 appends and a restart over the same data dir fails to start
  ("Cannot re-apply logs: need logs from index 0, but purged up to
  T1-N1.999"). Under the default cadence (4,000, with openraft keeping
  1,000 behind the snapshot) a shard reaches this after ~5,000 entries.
- `tests/restart_after_purge.rs` pins the refusal (slow tier), so Tier 2
  stays green; the fix makes it fail and it is then inverted.
- **D28a** (architect) is owed: persist the shard snapshot, or
  `SnapshotPolicy::Never` as the keymanager does. No ADR settles it:
  ADR-030 assumes restarted nodes recover by snapshot transfer, and
  ADR-040 §D6 is 28b's snapshot work. Reported for the owner as urgent.

### Phase 28a step 5: #371 reproduced; D28b owed (2026-12-17)

- A hydrator unit test reproduces #371 without a cluster. A namespace
  known only through its `NamespaceCreate` delta is gone after a restart
  over the same `FjallStorage`, and the hydrator is stuck retrying the
  next `Create` into it. The test pins the defect.
- **D28b** (architect, ADR-040 §D11) is still owed. The fix waits on it.

### Phase 28a step 6: the I-C2 edges from #343 (2026-12-17)

- **Cross-tenant: a latent defect, pinned.**
  - Under opt-in global-hash dedup, tenant B's dedup hit on tenant A's
    chunk is a reference to a row B lacks, and is not counted. Deleting
    A's object then tombstones a chunk B reads.
  - A log-SM unit test pins this.
  - Production pins `TenantIsolated` (`runtime.rs:2399`) and ships no
    way to opt in, so the defect cannot be reached today.
  - The fix needs a seeded row for B and a reclaim that checks every
    tenant's row. It must land before any opt-in ships.
  - Found on the way: `InMemoryGateway::new` defaults to `CrossTenant`,
    against I-X2 as amended by G37. Only tests rely on it.
- **Overwrite leak: from a code read, not run.** Rebinding a name
  (`name_insert`) releases nothing, so an overwritten object's chunks
  keep their references and are never reclaimed. This is a resource
  leak and does not break a safety clause. A test is still owed.
- **Revive after `DeleteFragment`: owed as D28d** (architect). A Create
  that references a tombstoned row revives it, but the row's fragments
  may already be reclaimed. Two options: refuse the reference (the
  gateway must then rewrite the chunk), or fence the reclaim on a
  revival check. No ADR settles it.
- **Multipart:** it goes through the same Create delta as a single-part
  object, so the #343 count covers it. #374 item 1's tests cover
  finalize. No end-to-end refcount test.

### Phase 28a step 7: #335 gate 1 on ADR-051 rev 2 is BLOCK; D28e owed (2026-12-17)

An adversary review read the code against rev 2 and returned **BLOCK**.
I re-checked findings 1 and 2 myself.

1. Interim Alternative C ("reclaim nothing while any hold exists
   anywhere") cannot be seen.
   - Holds live in a per-process `HashMap` (`kiseki-control/src/retention.rs`).
     They are not replicated and not persisted, so one node's scrub
     never sees a hold set on another node.
   - A restart drops them. `SetRetentionHold` acks before any durable
     commit.
   - So C fails open, and §4's "its success is true" is false.
2. `DecrementChunkRefcount` carries only `(tenant, chunk)`
   (`raft_store.rs:101`), and parked decrements are a bare count. So
   rev 2 §1's `released_by` needs a command and proto change, and
   namespace sets in parked entries. The ADR does not say so.
3. `released_by` would vanish with its row: rows are not in the snapshot
   (#220), and the scrub reads an absent or unreadable row as orphaned.
   While any hold is active, absent must mean keep.
4. Must address in implementation:
   - The scrub oracle is hard-wired to shard 1 and tenant 1
     (`runtime.rs`).
   - An org-scoped hold is stored in the namespace field, so
     `held(ns)` never matches it.
   - Hold → shred order is unenforced: `ShredTenantKeys` consults no
     hold.
   - A scrub pass checks the hold, then deletes, with no re-check in
     between (a race).
5. Note: the scrub's chunk age is process uptime (`scrub.rs`), an I-C2
   fail-open after 24 h when combined with #220. Not yet reproduced.

**D28e** (architect) is owed:
- where holds become durable and replicated (a log command, or an
  ADR-040 store);
- amendments to ADR-051 §1, §2 and §4 as above.

#335 is not built until then. I-C2b stays UNBUILT.

### Phase 28a step 8, and where 28a stands (2026-12-17)

- Step 8, #360, `063d33c4`: the single-server BDD harness spawns through
  `install_pdeathsig` + `supervisor::spawn`. I SIGKILLed a running
  single-node scenario's test process, and its server exited with it.
- 28a's exit is **not met**:
  - fixed: #344, #374 items 1–4 and 6, #373 items 1, 2 and 4, #360;
  - reproduced and pinned, fix owed on a decision: #372 (D28a),
    #371 (D28b);
  - I-C2 edges recorded: cross-tenant latent and pinned, overwrite leak
    from a code read, revive owing D28d;
  - I-C2b blocked on D28e (gate 1 BLOCK).
- Still open: #373 items 3 and 5; #374 items 5 and 7.
- Owed decisions from 28a: D28a (urgent: a shard cannot restart after
  ~5,000 entries), D28b, D28d, D28e.
- Next by the plan order: 29 step 1 (#339 remainder).

### Tier 2 on #381 found a scrub defect hidden since Phase 16e (2026-12-17)

- Tier 2 failed 1 of 395 scenarios: a 3-node `RepairChunk` returned
  `repair_errors=1` for a chunk every node held. #374 item 6 surfaced
  it by ending the "repaired == 0 means healthy" misreport.
- Two causes, both fixed in `8ac63379`, each with a test red first:
  - `UnderReplicationScrub::run_ec` treated a `Replication` strategy
    as EC. The runtime always sets a strategy, so below the EC
    threshold every scrub probed replicas as EC fragments. Healthy
    chunks read as one copy, and the periodic scrub's "repairs" failed.
  - `FabricAvailabilityOracle` never probed the local node.
- Locally after the fix: the repair, scrub and `RepairChunk`
  scenarios pass (6, 2, 4); `make` passes.

### Phase 29 step 1: I-Auth1 WIRED (2026-12-17)

- The three listeners #339 left open now terminate TLS with the CA
  and CRL, and fail closed:
  - **Keyserver gRPC.** It moved off tonic's TLS, which takes no CRL,
    onto the shared acceptor, now `kiseki_transport::grpc_tls`. Red
    first: a revoked storage-node certificate fetched the master key.
  - **Advisory TCP stream.** It was plaintext.
  - **Native TCP-framed binding.** It was given `None`, so with TLS
    configured it never started.
- Tests:
  - the CRL scenario covers both stream listeners;
  - a keyserver binary test covers the gRPC listener.
- Mutants killed:
  - each stream listener back on plaintext;
  - `verification/mutants/I-Auth1.patch`, which drops the CRL
    centrally.
- The harness now gives each node its own advisory-stream and
  TCP-framed port. Every node used to race for 9102 and 9103.
- **Row: UNBUILT → WIRED.** It is not ENFORCED: the revocation
  decision is rustls's verifier, with no Anneal unit.
- Not built:
  - **CRL reload, owed as D29e.** The CRL is read at start only, and
    no ADR settles a reload source, cadence or failure behaviour.
    ADR-042 §5.5's per-connection re-validation cites a CRL/OCSP path
    "(ADR-023)" that ADR-023 does not contain, and
    `KISEKI_CERT_REVAL_INTERVAL_MS` is not implemented.
  - NFS over TLS has no scenario.
  - The FUSE mount dials TCP-framed in plaintext, so it cannot mount a
    TLS cluster.
- Gate: 27 UNBUILT, 9 WIRED, 9 ENFORCED.
- Checks:
  - `make` passed (2820 + 124);
  - the CRL scenario passed locally (14 steps), as did the keyserver
    binary tests (8).
  - Tier 2 has not run yet.

### Phase 27 prep: two survey findings fixed (2026-12-17)

Re-checked before anything that waits on D27a. Both are defects under
either D27a option.

- **I-V2.** The stream processor's multi-shard minimum kept the first
  shard's position, and an unreadable shard was skipped. A view could
  advance past the slower shard.
  - Fixed: positions now fold with `min`, and a failed read holds the
    view where it is.
  - Latent in production, where the one view has one source shard.
- **I-CS2.** Every watermark advance stamped `last_advanced_ms = now`,
  even a 1,000-delta window that stopped short of the tip.
  `bridge_I_CS2`'s `hserve` assumes the stamp marks a moment when the
  view had caught up.
  - Fixed: `ViewOps::advance_watermark` takes
    `caught_up_at_ms: Option<u64>`, and the processor stamps only when
    every source shard was read to its tip.
  - Unchanged: an idle view that has caught up is not re-stamped, so a
    BoundedStaleness view on a quiet shard goes stale. Left to D27b.
- Each fix has a test that failed against the old behaviour.
- Rows stay UNBUILT pending D27a and D27b.
- Checks:
  - `make` passed (2821 + 124);
  - the view and staleness scenarios passed locally (6 and 2).
  - Tier 2 has not run yet.
- Not re-checked yet, from the survey: `MemGateway::read` gating on every
  view, the only view tracking the bootstrap shard, and
  `last_written_seq`. All three depend on what D27a decides the view is.

### Phase 29 step 2: I-A6 WIRED; StorageAdmin authorization (2026-12-17)

- I-A6 needs the admin's identity. ADR-025 is where that identity comes
  from (an admin-OU certificate), and its authorization was unbuilt:
  `StorageAdminService` checked nothing. Any CA-signed certificate,
  including a tenant's, could call every RPC.
  - Recorded as item 12 of the shipped-surfaces escalation.
  - Fixed when TLS is configured: `admin_interceptor` requires
    `OU=admin` and passes `CN=<cn>` on to the handler.
- `SetTuningParams` records one audit event per changed parameter:
  name, old value, new value and admin.
  - `TuningStore::set` now returns the value it replaced, so the old
    value is the one actually overwritten.
- Tests:
  - scenario `@lemma:I-A6` on a 1-node mTLS cluster;
  - a unit test of the audit events;
  - a unit test of `admin_identity`.
- Mutants killed:
  - the emission removed (`verification/mutants/I-A6.patch`);
  - the interceptor not installed.
- **Row: UNBUILT → WIRED.** Gate: 27 UNBUILT, 9 WIRED, 9 ENFORCED.
- **Owed: D29f.** The SRE roles (on-call read-only, incident response
  with scrub and repair) appear in `storage-admin.feature` and
  `docs/security/authentication.md`. No spec names their OU values or
  the RPC table, so an SRE certificate is refused for now.
- The audit sink is still the node's in-memory log (D29a).
- Checks:
  - `make` passed (2821 + 124);
  - the scenario passed locally.
  - Tier 2 has not run yet.
- Also checked in step 2:
  - **I-D2 and I-N6 have no live transitions to audit.**
    - No production code moves a device's state.
    - Every drain is refused (#342).
    - Both rows now say what has to exist first.
  - **I-NG23.** The native server has no audit handle.
  - **I-NG7, partly.** The native SAN interceptor's boundary refusals go
    to `NullAuditSink`.
  - **I-WA8.** The advisory service never identifies the calling tenant
    (I-WA3 unbuilt), so lifecycle events have no tenant shard to go to.
  - **I-NG23.** The lease events' shape waits on I-NG7's, and so on D29b.
  - Step 2 stops here. The remaining (A) classes each need something
    built first, or an owed decision (D29a, D29b).

### Phase 28b: §D6.2 base transfer, build opened (2026-12-18)

The owner asked to land §D6.2 and continue; that also settles D28c (build
it, no interim). D1 (hydrator pull) and D4 (wipe and refuse) were decided
2026-12-16. Construction, decided by the implementer:

- **Attribution.** A new keyspace records which log shard's hydrator last
  wrote each composition row and each name binding, written inside
  `apply_hydration_batch` from `batch.shard_id`. `Composition.shard_id` is
  the namespace's shard, so it cannot serve.
- **Layout (D4).** A store with a schema stamp but no layout stamp is the
  old layout and is refused at open; a fresh store is stamped.
- **Export.** The donor serves `(κ_p, p)` from one fjall snapshot across
  every page: rows attributed to the shard plus `p` = its
  `last_applied_seq`, read from the same snapshot. Records travel as the
  store's own encoded bytes, so wrapped secrets stay opaque. A donor whose
  hydrator for the shard is halted refuses.
- **Install.** The receiver collects every page, then one atomic batch
  replaces the shard's rows, sets `last_applied_seq = p`, and clears halt
  and stuck state. It installs only if `p + 1 >= earliest_visible_seq`
  (the bundle closes the gap) and `p` exceeds its own position (never
  regress). Rows attributed to another shard are not overwritten.
- **Channel.** A new aux tag on the Raft transport carries opaque bytes;
  `kiseki-log` routes it to a source the runtime registers, since it
  cannot name composition types.
- **Trigger.** A halted hydrator with a fetcher tries each peer voter,
  throttled; it stays halted (and the node answers 503, I-CP5b) until an
  install succeeds.
- Known limit: the receiver holds the bundle in memory until the install.
- **Landed on the branch (2026-12-18).**
  - **Steps 1–3 of 28b.**
    - D28c is settled by building §D6.2: no interim.
    - ADR-040 is amended as rev 6. The install is atomic with the
      hydrator's `last_applied_seq`, D1's pull is recorded, and §D6.3's
      "compaction is off" premise is marked superseded.
    - §D6.2 is built as recorded above.
  - **Found during the build.** `earliest_visible_seq` answered 0 for a
    fully pruned log ("no compaction"). A wiped node at position 0 would
    therefore never have halted, so it would never have pulled. It now
    answers `min(B, tip + 1)`.
  - **I-L4: UNBUILT → WIRED.** Gate: 25 UNBUILT, 11 WIRED, 9 ENFORCED.
  - **Escalation.** The 2026-12-14 pruned-shard escalation is resolved
    for the reachable case.
  - **Checks.**
    - The scenario was red before the build and is green after it.
    - Unit tests cover attribution, install, refusal, paging and
      routing.
    - A mutant reverting the `earliest_visible_seq` fix **survived** the
      scenario, whose prune keeps one delta. That case has a unit test
      only.
    - `make` passed (2835 + 124).
    - Tier 2 has not run yet.
  - **Not done in this step.**
    - The pull uses plaintext transport, as the watermark gather does,
      and does not follow Raft mTLS. Under Raft TLS both would fail
      closed: no prune, so no pull is needed.
    - #372: a shard that cannot restart after an openraft purge.
    - #220 and #241: the snapshot does not carry chunk state.
    - The 28b remainder: #338 split atomicity, #342 the membership
      adapter, and #338 merge.
  - Also found: two old kiseki store trees under `~/.config/gh/kiseki`
    and `~/.config/gcloud/kiseki` (2026-06-03, 574 MB). The tier
    resolver can place stores on any mount in the device inventory.
    Reported to the owner, not deleted. On 2026-12-18 they turned out
    to be fjall stores, not gh or gcloud data, and neither path is a
    mount. With the owner's leave they were deleted. The owner confirms
    there is no production install and this is the only dev box doing
    work, so membership work (#342) carries no live-cluster risk.
- **Owed: D28f, split ordering and rollback (28b step 4, #338).** I-L17
  needs the map change and the new shard's creation to be one atomic
  update. They live in two Raft groups: the control plane and the shard
  log. The split escalation records ordering and rollback as "still
  undecided under any option", and no ADR settles them. Step 4 waits on
  D28f.
- **#342 (step 5) is unblocked by §D6.2.** `guard_replica_add` refuses to
  add a replica once history is pruned, because the joiner could not
  obtain the base. A joiner's hydrator now halts on the gap and pulls the
  base. Lifting the guard is part of #342's membership-adapter build.
- **Lean after §D6.2 (checked 2026-12-18): no change needed.**
  - #387 touched no `*_kernel.rs` and nothing under `verification/`.
  - `HydratorCompactionGap` installs `(base, p)` on a halted shard iff
    `lastAppliedSeq ≤ p`, in one step with `lastAppliedSeq`. This is
    rev 6's atomicity.
  - The code installs only if `p > last_applied` and the retained log
    starts at or before `p + 1`. That guard is stricter, so every install
    the code makes is one the model allows.
  - The `earliest_visible_seq` fix is below the model, which takes gap
    detection as an event. Its unit test covers it.
- **28b step 5 (#342) started 2026-12-18**, branch
  `parity/342-membership`.
- **#342 needs a node outside each shard's voter set, and none can
  exist (found 2026-12-18, by reading).**
  - I-N3 requires a replacement voter on a surviving node that is not
    already in the shard's voter set. I-N4 requires the operator to add
    that node first.
  - ADR-026 §"Raft group configuration" says a log shard group has 3
    members spread across the storage nodes.
  - The code makes every node a voter of every shard:
    `RaftShardStore::initialize_shard` passes `self.peers`, the whole
    static peer map, to `initialize_membership`. The control-plane group
    is the same.
  - No path adds a node to a running cluster.
  - So on any cluster a drain either has no replacement host or, if it
    only removed the target, would break I-N3's wording. This layer is
    wrong: the code does not build ADR-026. The spec is not in question.
  - Building ADR-026's 3-of-N placement changes every cluster with
    more than 3 nodes. A non-member node must route through the shard
    map's leader endpoint. Scope and order: **D28g, owed (owner)**.
- **D28g decided 2026-12-18 (owner): build ADR-026's 3-of-N placement
  first.** Each shard gets 3 voters chosen by placement. A node that is
  not a member routes through the shard map's leader endpoint. #342's
  drain is then built against a 4-node cluster. This takes several PRs.
- **D28a decided 2026-12-18 (owner): persist the shard snapshot**
  (ADR-040 §D6). Purging stays on, and a restart loads the snapshot.
  `SnapshotPolicy::Never` was rejected.
- **Order from here:** D28a (#372, urgent), then D28g placement, then
  #342's drain. Step 4 (#338) still waits on D28f.

### Phase 28b: #372, the shard snapshot persisted (D28a; 2026-12-18)

- **Decision applied:** D28a, persist the shard snapshot (owner,
  2026-12-18).
- **Build.**
  - `ShardStateMachine` writes each snapshot it builds or installs to
    `<data_dir>/raft/shard-<id>.snapshot`. The write is a temporary file,
    `fsync`, rename and a directory `fsync`. It happens before the
    builder returns, so before openraft may purge behind the snapshot. A
    failed write fails the snapshot, and the log stays.
  - An empty machine (a restart) offers the file as its current
    snapshot. openraft's startup installs it, then re-applies the
    retained log.
  - The snapshot image gains a third section, after the topology: the
    shard's `cluster_chunk_state` rows and its parked decrements. Before
    this, a restore lost them (#220's restart gap). Once every restart
    goes through a snapshot, that loss would have hit every restart.
- **Checks run.**
  - `tests/restart_after_purge.rs` is inverted. It now requires the
    restart to succeed with all 2,000 deltas and the tip back, and it
    passes (36 s, slow tier).
  - Mutant: with the snapshot path not wired, the test fails with #372's
    own "Cannot re-apply logs ... purged up to T1-N1.999". Killed.
  - New unit tests:
    - `chunk_accounting_survives_a_snapshot_install`. A mutant that skips
      the chunk restore fails it. Killed.
    - `a_built_snapshot_is_persisted_and_offered_after_a_restart`.
  - The state machine's 29 tests pass.
- **Not done.** #220's other half: an image with inline payloads can
  exceed the Raft frame cap on transfer. No multi-node restart scenario
  was added; the single-node test is the reproduction #372 recorded.

### D28g scope: what 3-of-N placement breaks (survey, 2026-12-18)

A delegated survey read the code (claims marked inferred were not
checked; nothing was run). Every node runs every shard locally today,
and the read path depends on it:

- **Reads (the biggest risk).** A node builds its name index only from
  its own copy of each shard log. On a non-member the hydrator gets
  `ShardNotFound`, logs it at debug, and moves on (`hydrator.rs`
  ~:492). GETs and LISTs there would return 404 for objects that
  exist, and nothing would report it.
- **Intent recovery.** `cluster_size = self.peers.len()`
  (`raft_shard_store.rs` ~:1092) feeds the committer's recovery
  threshold, `N − min_acks + 1`. With 6 nodes and 3 voters, a new leader
  would never drain.
- **Writes.** `put_intent_and_fan` and the `*_with_forwarding` paths
  fail with `ShardNotFound` on a non-member before any forward.
- **Shard map.** It stores only `leader_node`, which is set at create and
  split time and never updated. It has no member list. `leader_data_addr`
  ignores `KISEKI_PEER_DATA_ADDRS`.
- **Apply hook.** It creates every shard on every node. `on_split`
  reads the tenant from the local source shard.
- **BDD.** The 3-node harness is unaffected. Scenarios on the 6- and
  20-node clusters assume every node knows every shard.

Order of the build, under the owner's D28g wording (a non-member routes
through the shard map):

1. Add a member list to the shard map, chosen per I-L12 at create and
   at split.
2. Create and initialize a shard only on its members. The bootstrap
   shard stays on every node.
3. Set `cluster_size` from the member count.
4. Forward writes, and name reads, from a non-member to a member.
5. Update the BDD steps.
6. Then #342's drain.
- **D28g staging decided 2026-12-18 (owner): learners first.**
  - Stage 1: each shard has 3 placed voters, and every other node is a
    Raft learner. Learners hold the full log, so local reads, hydration
    and forwarding keep working. The #342 drain then promotes a
    caught-up learner and removes the target.
  - Stage 2, later: replace the learners with forwarding through the
    shard map. This is ADR-026's goal of a constant number of groups
    per node.
  - This replaces the survey's build order above for stage 1.

### Phase 28b: D28g stage 1, 3 placed voters and learners (2026-12-18)

- **Build.**
  - The shard map (`ShardRange`, `ShardRecord`, the control-plane
    `ShardSnapshot`, `RecordSplit.new_members`) carries each shard's
    voters. `place_members` takes the leader, then the next nodes in
    order, all distinct, up to `SHARD_REPLICATION_FACTOR = 3`. Namespace
    create and split place them. An empty list means every node votes:
    the bootstrap shard, and older records.
  - The apply hook hands members to `RaftShardStore::set_shard_voters`
    (`ApplyHook::on_shard_members`) before it creates the shard.
    `initialize_shard*` makes only those nodes voters. The committer's
    recovery threshold (`cluster_size`) counts voters, not nodes.
  - On the leader, every ~500 ms, `ensure_learners` adds each configured
    peer that is not yet a member as a non-blocking learner.
  - **Quorum fix found on the way.** The intent-fan coalescer counted the
    local copy as a voter's in every case (`voters = peers + 1`). On a
    learner, an acknowledged write could then sit on a single voter,
    while recovery gathers only from voters. The local copy now counts
    only when the local node is a voter. Before membership exists the
    old reading is kept.
  - `ShardInfo.voters` and the `voters` field of
    `/cluster/shards/{id}/leader` expose the voter set.
- **Checks run.**
  - New scenario "A namespace's shards have 3 voters and every other node
    as a learner (ADR-026)" on 6 nodes passes. With the placement
    discarded it fails. Killed.
  - GH #111's 6-node multi-shard forwarding scenario passes. It writes to
    node-1, which is now a learner on most shards, and reads back from
    node-2.
  - Unit tests: `a_learners_local_copy_does_not_count_toward_quorum`.
    With the voter check forced true it fails. Killed.
    `shard_members_are_three_distinct_nodes_from_the_leader` also runs.
- **Known limits.**
  - The watermark gather reads only voters. A learner whose hydrator
    falls behind a prune halts and pulls the base (§D6.2).
  - A node removed from a shard entirely would be re-added as a learner
    by `ensure_learners`. #342's drain needs an exclusion set for
    evicted nodes.

### Phase 28b step 5: #342 drain, design (2026-12-18)

Settled by ADR-035 and D28g stage 1; nothing owed.

- **Node state in the control plane (ADR-035 §2).** A new
  `ControlCommand::SetNodeDraining { node_id, draining }` is replicated.
  The apply hook hands the draining set to `RaftShardStore` on every
  node.
- **Leaders act locally.** Each shard leader, on its ~500 ms tick:
  - skips draining nodes when it adds learners;
  - for each draining voter, if a learner that is not draining has
    caught up (`can_promote_caught_up_learner`), adds it as a voter,
    then removes the target entirely. This is promote-before-remove, so
    the shard never drops below RF (I-N3).
  - A leader that is itself draining first hands leadership to another
    voter (I-N2).
  - A shard whose voters are every node (the bootstrap shard) has no
    learner to promote. It drops the target only while at least RF
    voters remain.
- **Admission (I-N4).** `POST /admin/drains` refuses unless enough
  non-draining nodes remain to hold RF voters. Otherwise it submits the
  command. Cancellation (I-N7) submits `draining: false`. Replacements
  already made stay.
- **Done-when (#342):** a 6-node scenario tagged `@lemma:I-N3`, with a
  killed mutant.

### Phase 28b step 5: #342 built, I-N3 WIRED (2026-12-18)

- **Built** to the design above.
  - `ControlCommand::SetNodeDraining` keeps the draining set in the
    control-plane state and its snapshot. The apply hook copies it to
    each node's `RaftShardStore`.
  - `drain_driver` runs on every node. For each shard the node leads it
    plans one step per tick: hand off leadership (I-N2), promote a
    caught-up learner (I-N3), remove the target, or remove a draining
    learner.
  - `POST /admin/drains` checks I-N4 with `can_drain_node`. Cancel
    replicates `draining: false`.
  - New placements skip draining nodes, at namespace create and at
    split. `ensure_learners` skips them too.
  - The old refusal (`DRAIN_EXECUTION_WIRED`) and its test are gone.
- **Checks run.**
  - New `@lemma:I-N3` scenario on 6 nodes passes: every shard ends with
    3 voters, node-2 holds no slot, and the data reads back from node-3.
  - `verification/mutants/I-N3.patch` stops spawning the driver. Killed:
    node-2 stayed a voter.
  - The 3-node refusal scenario is now I-N4's "insufficient capacity to
    maintain RF=3", and it passes. The other "(I-N" scenarios pass
    (7 in total).
  - `plan` unit tests cover promote-before-remove, the leader handoff,
    all-voter shards, learners, and followers.
- **Gate:** 24 UNBUILT, 12 WIRED, 9 ENFORCED.
- **Not done.**
  - ENFORCED needs a kernel ⇒ lemma bridge for I-N3.
  - I-N5's concurrency cap (I-SF4).
  - I-N6 drain audit events, and the `Draining → Evicted` state (the
    in-memory `DrainOrchestrator` is still test-only).
  - Native-client steering and pNFS layout recall on drain. These went
    through the orchestrator's event bus, which production never fed.
  - The scenario checks the end state, not every intermediate step.
- **Tier 2 on #391 (2026-12-18):** the job was cancelled at its
  45-minute limit. GH #255's write step hung in its first 12,000-object
  phase, which runs before any drain. Each PUT used a client with no
  timeout, so one unanswered request blocked the step forever. Each PUT
  now times out after 30 s and retries until its 60 s deadline, so a
  repeat fails with a message instead of a cancel. Why the server left a
  PUT unanswered on CI is not known. The scenario passed twice locally on
  this branch.
- **Tier 2 on #391, second cancel (2026-12-18): root cause.** The I-N3
  scenario used the shared 6-node singleton and left node-2 drained.
  GH #255 runs next on that cluster, writes round-robin through every
  node (node-2 included), and its write phase stalled until the job
  limit. Reproduced locally: running the `multi-node-raft` feature in CI
  order stalled #255 at the same step; #255 alone passes. The drain
  scenario now uses its own 6-node cluster (`acquire_cluster_6_drain`).
  The 30 s PUT bound from the first cancel stays.
- **Product gap this exposed (recorded, not fixed).** ADR-035's table:
  a Draining node serves "existing shards only", and an Evicted node
  serves nothing. Without the Evicted state, a fully drained node stays
  Draining and keeps accepting S3 requests for namespaces it holds no
  slot in, and those PUTs stalled instead of being refused. The harness
  wrote no node logs (`KISEKI_HARNESS_LOG_DIR` unset), so where they
  stall is not known. This waits on building Eviction (I-N1, ADR-035
  phase 3).

### Phase 28a: #373 item 3, control-plane apply is deterministic (2026-12-18)

- **Was:** the control state machine set `inventory_change_ms` and
  `policy_change_ms` from the apply-time wall clock, so replicas held
  different catalogs.
- **Now:** the clocks come from the replicated entry, as item 1 did for
  the log.
  - `inventory_change_ms` is the max of its current value and the
    inventory's `refreshed_ms`, which the proposer stamps.
  - `SetPlacementPolicy` and `SetWorkloadParams` gain `at_ms`
    (`#[serde(default)]`, so old entries read as 0), and apply takes the
    max of the current value and `at_ms`.
  - No production code proposes either command today, so no caller
    stamps `at_ms` yet; the next one must.
- **Checks:** `replicas_applying_the_same_entries_later_agree_373`
  applies the same entries to two replicas 5 ms apart and requires equal
  catalogs. With the apply-time clock put back it fails.
- **Seen, not fixed:** I-DI6's idempotency check compares the whole
  inventory, `refreshed_ms` included, so a periodic refresh of an
  unchanged inventory counts as a change.
- #373 items 1–4 are now fixed. Item 5 (latent) is still open.

### Phase 28a: #374 item 5, one Maintenance semantics (2026-12-18)

- **Was:** the Raft store kept maintenance as a flag over the lifecycle
  state. The mem and persistent stores overwrote the state, so
  `set_maintenance(false)` forced Healthy and clobbered Splitting,
  Merging or Retiring.
- **Now:** the mem store (the persistent store delegates to it) keeps the
  same flag. Health, the append check and the split admission read
  Maintenance over the lifecycle state, and clearing the flag restores
  that state.
- **Found by the change:** `merge::prepare_merge` called
  `set_maintenance(true)` to stand in for "mark Merging", relying on the
  overwrite. But maintenance refuses writes, and a merge must not
  (I-O1, ADR-034). Its only caller is a BDD step that sets Merging itself
  right after. The call is removed. Production merges are still refused
  (#338).
- **Checks:** `clearing_maintenance_keeps_the_lifecycle_state_374`.
  The `log.feature` merge scenario failed with the overlay alone
  (Maintenance where Retiring was expected), which is how
  `prepare_merge` was found.

### Phase 28a: #374 item 7; D28h owed (2026-12-18)

- **`cancel_drain`, fixed.** I-N7 allows cancellation only "while the
  node is in `Draining`". The orchestrator accepted any state that may
  move to Active, so cancelling a Degraded or Failed node made it Active.
  It now refuses with `InvalidTransition` unless the node is Draining.
  - Test: `cancel_drain_refuses_a_node_that_is_not_draining`. Red with
    the old check.
  - The orchestrator is still not on the production drain path, which
    goes through `SetNodeDraining` (#342). That path's cancel replicates
    `draining = false` and has no node-state machine yet (I-N1 Evicted is
    unbuilt), so the same rule has nothing to apply to there.
- **Federation `register`, not changed. Owed D28h.** `register` upserts a
  peer as Active, so it brings back a `Deregistered` one. No spec line
  says deregistration is terminal: no invariant, ADR or feature mentions
  it. `register` also has a production caller
  (`kiseki-control/src/grpc/control_service.rs:472`), where
  re-registering may be intended. D28h: is `Deregistered` terminal (as
  I-N1 makes `Evicted` for nodes), or may a peer re-register?
- #374 is open only for D28h.

### Phase 28a: #373 item 5 (2026-12-18)

- **`RotateToEpoch` to an unknown epoch** cleared `is_current` on every
  epoch, leaving none current. Both apply sites (`raft/state_machine.rs`
  and `raft_store.rs`) now change nothing for an unknown epoch. The state
  machine answers `RotationRefused { current }`.
  - Test: `rotate_to_an_unknown_epoch_keeps_the_current_one`. Red with
    the guard disabled.
- **The audit state machine's snapshot** failed to build whenever it held
  a tenant shard. The issue guessed this; the run confirmed it:
  serde_json refused `ShardKey::Tenant` as a map key ("key must be a
  string"). The shards are now serialized as `(key, shard)` pairs.
  - Test: `a_snapshot_with_a_tenant_shard_round_trips_373`. It failed
    with that error before the change.
  - A snapshot in the old map form would no longer parse. None can exist
    with a tenant shard, and the audit state machine has no production
    caller (the server's audit log is in memory, D29a).
- #373 is now fully fixed and can close once this merges.

### #220's frame-cap half: D28i owed (2026-12-18)

- **What holds today (read from the code).** `build_snapshot` returns a
  snapshot over the frame cap. It increments
  `kiseki_log_snapshot_over_rpc_cap_total`, and the peer's transport then
  rejects the frame. Any shard whose image exceeds ~128 MiB (for example
  ~30,000 inline 4 KiB objects) cannot reach a learner or a restarted
  follower by snapshot.
- **Two layers together leave no admissible behaviour.**
  - ADR-041 F-M3 says the builder caps its output at
    `MAX_RAFT_RPC_SIZE - WIRE_FRAME_OVERHEAD_RESERVED`. The code returns
    the snapshot anyway, which is a recorded ist deviation.
  - ADR-030 / I-SF5 say snapshots include inline content.
  - Neither says what happens when the content exceeds the cap.
- **D28i (architect), owed:**
  - (a) stream the snapshot in chunks over the multiplexed transport
    (an ADR-041 amendment); or
  - (b) leave inline payloads out of the image, so a follower fetches
    them from peers, as §D6.2 does for bases (an ADR-030 / I-SF5
    amendment); or
  - (c) raise the cap per deployment (`KISEKI_RAFT_MAX_RPC_BYTES`
    exists) as a recorded stopgap only.
  - D28g's learners make this more pressing: every new learner of an
    inline-heavy shard needs a snapshot.
- #220 stays open on D28i. Its chunk-state half was fixed by #389.

### Correction: the §D6.2 base pull is not plaintext (2026-12-18)

- The Phase 28b §D6.2 record says the pull "uses plaintext transport…
  and does not follow Raft mTLS". **That was wrong when written.**
  Since `41bb343d` (#339, 2026-12-16) the server installs one Raft TLS
  config (`install_cluster_tls`), and every Raft client, listener and aux
  call given `None` uses it. `fetch_shard_base_page` goes through
  `rpc_call_aux` → `get_or_create_aux_mux_pool`, which applies that
  fallback (`kiseki-raft/src/tcp_transport.rs:1251`). The watermark
  gather and the intent fan take the same path.
- **Evidence:** a code read, plus #339's scenario that the Raft listener
  refuses a non-fabric certificate and a plaintext peer. No test drives
  an aux call against a TLS listener specifically.
- The stale comment at `raft_shard_store.rs` (`intent_gatherer`) that
  said the opposite is corrected. The "plaintext base pull" item is
  removed from the open list.

### #274, the intent-sync transport test race (2026-12-18)

- **Mechanism, as the issue gives it.** `find_ports` frees a port before
  the node binds it. A parallel test binary can take the port, and the
  connect probe accepted the stranger. Every kiseki-log test binary used
  the same shard id, so the stranger answered an empty, successful
  gather.
- **Fix (tests only):**
  - `test_shard()` is random per test process.
  - `spawn_node` picks its own port and keeps it only if the listener
    answers a gather for this process's shard. Otherwise it drops the
    node and tries a new port, up to 5 times.
  - A stranger on the "dead" address is skipped the same way.
- **Checks:** `a_foreign_listener_is_not_taken_for_ours_274` puts a node
  hosting a different shard on a port. A plain connect succeeds there,
  which is what the old probe accepted; the new probe refuses it. All 4
  tests in the file pass.

### #216 re-read: D28j owed, one bug to confirm (2026-12-18)

- **This is how the stray `~/.config/gh/kiseki` and
  `~/.config/gcloud/kiseki` stores (deleted 2026-12-18) got there.** In a
  sandbox the only writable mounts are binds of directories such as
  `~/.config/gcloud`. Discovery keeps them: it drops read-only mounts,
  non-`/dev` sources and bind-mounted *files*, but not bind-mounted
  *directories*. ADR-049 D1 step 2 includes untagged mounts "so
  auto-policies can use them", so the default policy chose them. That is
  ADR-049 as written, not a code defect.
- **Co-hosted nodes collide:** every node resolves
  `<mount>/kiseki/<tier>`, which is ADR-049's own layout (line 1306).
  Making the path node-unique, or preferring the data dir when a mount
  is shared, amends ADR-049. **D28j (architect), owed.** It affects
  dev and test only: one node per host in deployment.
- **Capacity double count: confirmed and fixed.** The capacity sums add
  every inventory entry, and a filesystem seen under two mount points
  was listed twice. `one_device_under_two_mount_points_is_counted_once_216`
  failed: one 947 GB filesystem counted as 1.9 TB, inflating the budgets
  I-DI8 and I-DI9 check. Discovery now keeps one mount per filesystem
  (`st_dev`): an operator-tagged mount if any, else the shortest path.
  ADR-049 D1 inventories devices, so no amendment is needed.
  - Not changed: ADR-049 D1 step 3's data-dir fallback is always added,
    so it is counted again when the data dir sits on a discovered mount.
    That is the ADR's own shape (the code notes an earlier dedup attempt
    broke CI), and it goes with D28j.

### Phase 28b: ADR-035 phase 3, eviction, design (2026-12-18)

- **Built here:**
  - `ControlCommand::SetNodeEvicted { node_id }` moves a draining node
    to `evicted_nodes` in the control-plane state and snapshot.
  - Evicted is terminal (I-N1): a later `SetNodeDraining` for that node
    changes nothing, so cancel (I-N7) cannot revive it.
  - The control-plane leader proposes it. Under D28g stage 1 every node
    hosts every shard as voter or learner, so the leader's local
    membership views cover every shard. It proposes once no shard lists
    the draining node as voter or learner.
  - `GET /admin/drains` reports Evicted.
- **Owed, D28k (architect):** how an Evicted node "serves no traffic"
  (ADR-035 table). Either the process exits once it sees its own
  eviction, or every client front door (S3, NFS, pNFS, native, FUSE)
  refuses with a typed error. ADR-035 says only "No". Until decided, an
  evicted node keeps answering, as a drained one does today.
- **Also recorded, not built:**
  - ADR-035's 2026-12-13 amendment says a catch-up timeout aborts the
    drain. The driver has no timeout: a learner that never catches up
    leaves the drain waiting forever.
  - I-N6 audit events.

### Phase 28b: eviction built (2026-12-18)

- Built to the design above:
  - `SetNodeEvicted`, with `evicted_nodes` in the control-plane state and
    snapshot.
  - Eviction is terminal: a later drain or cancel for an evicted node is
    a no-op in apply, and is not passed to the apply hook, so the shard
    store keeps excluding the node.
  - `drain_driver::spawn_evictor` runs on the control-plane leader and
    proposes eviction once `evictable` holds: no shard lists the node as
    voter or learner, and the views are not empty.
  - `GET /admin/drains` reports Evicted.
- **Checks:**
  - `eviction_is_terminal_and_only_follows_a_drain` and
    `a_node_is_evictable_only_when_no_shard_holds_it` (unit tests).
  - The I-N3 scenario now ends with "node-1's admin HTTP API reports
    node-2 Evicted". It passes. With the evictor not spawned it fails
    ("node-2 not Evicted within 30s"): killed.
- **Still owed or unbuilt:**
  - D28k: how an evicted node stops serving traffic.
  - The catch-up timeout that aborts a drain.
  - I-N6 audit events (`NodeEvicted` among them).

### Phase 28b: drain timeout built (2026-12-18)

- This implements ADR-035's 2026-12-13 amendment: a drain that has not
  completed within its bound is aborted, not pushed through.
- **How it works:**
  - The evictor (`drain_driver::evictor_action`) proposes
    `SetNodeDraining{draining:false}`, the same command `CancelDrain`
    submits, once a drain has been visible to the control-plane leader
    for `KISEKI_DRAIN_TIMEOUT_SECS`. The default is 30 minutes, a policy
    tunable.
  - The clock is the leader's own and is not replicated. A new control
    leader restarts it, which only lengthens the bound.
  - Replacements already made stay, as §4 requires on cancel.
- **What it found:** an aborted drain can leave a shard with 4 voters, a
  promotion done but no removal yet. §4 allows that, since RF is a floor.
  The new scenario asserts "at least 3", not the stage-1 shape of exactly
  3.
- **Checks:**
  - `the_evictor_evicts_aborts_or_waits` (unit test).
  - Scenario "A drain past its bound is aborted, not completed" (bound
    0). It passes. With abort disabled the drain completes and node-2
    ends Evicted, so the scenario fails: killed.
- **Not built:** a drain cancelled this way is not told apart from an
  operator cancel. I-N6's audit event would carry that difference, and
  I-N6 is still unbuilt.

### Phase 28b: I-N6 node lifecycle audit built (2026-12-18)

- **Events written.** Each is a system-scoped `AdminAction` event built
  by `drain_driver::node_lifecycle_event`:
  - Recorded by the node that took the request, with the operator's
    `admin` as actor:
    - `node N: DrainRefused (…)` on an I-N4 refusal;
    - `node N: Active -> Draining` on an accepted drain;
    - `node N: drain cancelled (I-N7)` on a cancel.
  - Recorded by the control-plane leader as actor `control-plane`, and
    only after the proposal commits:
    - `node N: Draining -> Evicted`;
    - `node N: Draining -> Active (drain aborted …)`.
- **Bug fixed on the way:** the evictor logged "drained node evicted"
  after an abort as well.
- **Checks:** each of the three drain scenarios now ends with an audit
  step that reads every node's audit log, joined, since no single node
  writes them all. All pass. With the evictor not appending, the I-N3
  scenario fails on the missing `Draining -> Evicted` event: killed.
- **Recorded, not changed:**
  - The audit store each node writes is the runtime's `AuditLog`. Whether
    that is I-N6's "cluster audit shard", replicated across nodes, is the
    same open question every ADR-057 admin action has. I-N6 is met here
    only as far as ADR-057's admin actions meet it.
  - The timestamp is filled by `append`. The reason is in the
    description.

### Phase 28b: the library drain orchestrator is dead (2026-12-18)

- **Found while re-checking the I-N1/I-N5 row.**
  `kiseki-control::node_lifecycle::DrainOrchestrator` is constructed in
  `runtime.rs` and stored in `UiState.drain`, but no request, gRPC
  service or task reads that field. Since #391 the HTTP drain goes
  through the control plane instead.
- **What follows:**
  - The #374 item 7 fix (`cancel_drain` only on Draining) and its unit
    test sit in code that no production path calls.
  - The `@library` drain scenarios in `multi-node-raft.feature` drive
    that orchestrator, so they witness nothing that ships. Two of them are
    "Drain refused at RF floor (I-N4)" and "Evicted state is terminal
    (I-N1)".
  - The live path's equivalents are the `@integration` I-N4 refusal
    scenario, `eviction_is_terminal_and_only_follows_a_drain`, and the
    I-N3/abort scenarios.
- **Owed, D28l (architect):** retire the library orchestrator and either
  retarget or delete its scenarios, or make it the control plane's apply
  side. Deleting tests and choosing a single home for node lifecycle
  is a scope decision, so neither is done here.
- The enforcement-map I-N1/I-N5 row is rewritten to the live path and
  names the dead one.

### Architect and adversary pass on the owed decisions (2026-12-18)

Four read-only delegates, one per decision family. Each formed its own
recommendation before seeing mine, then attacked both. I re-read the
strongest claims myself; those are marked *checked*. Nothing here is
decided: every item still waits on the owner or architect as marked.

**My proposals the review overturned**
- **D29f:** ADR-025 §H5 already names the roles, `sre-on-call` and
  `sre-incident-response` (*checked*). My names were rivals. Only the
  OU string is open (`sre` vs the role name).
- **D28b:** boot rehydration from the control-plane state machine exists
  (GH #192, *checked*). Persisting namespaces in the hydration batch
  would make a second truth. Instead, the CreateBucket fallback goes
  through control-plane `CreateNamespace` or refuses (I-L15).
- **D27c:** per-node scope contradicts theorem (R) and ADR-013 ("open()
  on any node"). Decided by the specs; per-node would need an escalation.
- **D28d:** "refuse the reference" fails on async surfaces, which ack
  before apply. Instead, a replicated `ReclaimChunk` command whose apply
  re-checks refcount, hold and pin; `DeleteFragment` only after it.
- **D26a:** shred is the tenant admin's power (glossary, *checked*), not
  an operator role. Rotation reuses ADR-025's admin OU.

**Amended**
- **D28f:** model split on ADR-034's copy-then-cutover (*checked*):
  `PrepareSplit` (unrouted, state Splitting), copy, fence the source,
  `CommitSplit` as the linearization point, `AbortSplit` ordered in the
  control log. Caller-side "discard if the commit fails" is unsafe: a
  timed-out commit may have landed.
- **D28i:** chunked streaming *and* a file-backed snapshot source (D28a's
  persisted file); chunking alone moves the bound into RAM.
- **D28k:** exit only after a durable eviction tombstone, with boot
  checking it; drain moves no chunk data, so whether drain must evacuate
  chunks first is an owner question.
- **D28l:** retiring the orchestrator removes the only
  `TopologyEvent::NodeDraining` producer (*checked*), so ADR-038's pNFS
  drain recall is unbuilt in production. Move the emit into the
  `SetNodeDraining` hook; mark the `@library` scenarios UNBUILT or
  retarget them.
- **D28h:** `deregister_peer` has no production caller (*checked*), so
  the case cannot occur today. Real defects: the returned peer id is a
  random UUID not stored; re-register silently replaces an endpoint.
- **D28j:** per-node path plus a lock file per tier directory.
- **D27a:** (a), but the store is per-shard `π(σ_s|≤last_applied)` plus
  the overlay, and "caught up" must be measured against a
  leader-confirmed index: a partitioned follower otherwise serves stale
  data as fresh.
- **D27b:** store the bound replicated (a `cluster_control` command), not
  in the in-process `ControlService`. Possible spec defect for the
  analyst: max(view, floor) lets a compliance floor loosen a stricter
  view.
- **D27d:** pins must block chunk reclaim too (clause (I) line 2), not
  only prune. Pins as named consumers in the shard state machine; release
  needs a new command; expiry on leader-proposed time.
- **D28e:** the delete path's `delete_distributed` fan-out
  (`mem_gateway.rs:2685`, *checked*) is a second reclaim path with no
  hold check; Alternative C must cover it. Holds go in the existing
  `cluster_control` Raft group. A delegate claimed the control plane is
  in-process only; that is true of `kiseki-control`'s `ControlService`,
  not of `cluster_control`, which already replicates namespaces, splits
  and node state (*checked*).
- **D26b:** per-tenant erasable record keys instead of snapshot plus
  purge (a purge crash loses every tenant's KEK); media remanence and
  backups need an analyst G-entry.
- **D26c:** this weakens I-T3 and Ax-K, so it is an analyst G-entry, not
  an ADR amendment; ADR-019 already fixes the in-process gateway. Require
  mlock and MADV_DONTDUMP on the key cache as a condition.
- **D26e:** key lookups by a keyed hash, sealing names and values, the
  key derived from the tenant root (not the epoch). The spec already
  decides this; architect can proceed.
- **D26f:** ADR-003 Rev 2 decides most of it. The verified
  `rewrap_ready_for_atomic_switch` compares counters only, so the
  cutover must read a per-epoch census; re-seal as a new envelope plus a
  swap (needs reconciling with I-C1 write-once).
- **D29a:** ADR-009 already decides a Raft audit shard. A single-group
  `OpenRaftAuditStore` exists with no production caller; the cost is
  making `AuditOps::append` fallible. `PersistentAuditStore` discards
  write errors (*checked*) and has an index race, so as an interim it is
  a recorded I-A1 violation, not an option.
- **D29e:** ADR-042 §5.5 already fixes a 60 s re-validation interval and
  session teardown. Reload by polling, reject a CRL that goes backwards,
  keep the last good one.

**Agreed:** D26d (no external KMS this phase), D29d (not now; I-WA3 is a
prerequisite), D29b (measure, against the decided sink; first decide
whether the record must be durable before the ack).

**D29c, ADR-057 gate 1: PASS-WITH-FINDINGS.**
- `api_drain` and its cancel take the actor from the request body, so the
  I-N6 records' admin identity can be forged by any token holder
  (*checked*; introduced today in Phase 28b).
- `audit_admin_action` hardcodes `storage-admin-rpc` (*checked*).
- `AuditOps::append` cannot fail, so §3's "fail closed" cannot be built;
  the transition commits before its record, so a crash between leaves an
  unrecorded transition.
- The keymanager audit sink is never set in production.

**Security findings outside the decisions (*checked*)**
- `ShredTenantKeys` admits any storage-node (`fabric`) certificate, so a
  compromised node can shred any tenant.
- The HTTP admin shred records every shred as a force override.

### Owner decisions on the reviewed items (2026-12-18)

- **D26a decided (owner):** the tenant admin shreds; a cluster admin may
  shred as break-glass, ideally with the tenant admin's acknowledgement.
  The break-glass rule when no ack comes is still to confirm (proposal
  below). Rotation stays with ADR-025's admin role.
- **D26b/D26c (owner):** the system is self-contained; no external
  crypto-shred. Scope of erasure proposed below for confirmation.
- **D28k decided (owner):** drain must move a node's chunk data off it
  before the node is evicted (a new I-N5 clause, analyst).
- **D29b decided (owner):** an audit record need not be durable before
  the client is acknowledged. Theorem (A)'s E_sec table marks data-plane
  operations as owed at once (route a), so this needs an analyst
  amendment moving that class to a bounded window (route c) before code
  relies on it.
- **D28h deferred (owner):** the federation peer lifecycle is future
  work.
- **D28e, D29f:** owner asked for trade-offs and a recommendation; open.

Confirmed by the owner the same day ("yes" to all four proposals):
- **D26a decided:** with the tenant admin's acknowledgement a
  break-glass shred runs at once. Without it, a cluster-admin shred
  needs a mandatory reason, approval by a second cluster admin, and a
  24 h window in which the tenant admin can object; it is audited as a
  force override. `ShredTenantKeys` must stop admitting plain `fabric`
  certificates.
- **D26b decided:** erasure is guaranteed for key material on live nodes
  and on a node that rejoins after the shred. Physical media remanence
  and backups are out of scope, recorded by an analyst G-entry (only an
  HSM closes them). Per-tenant erasable record keys, not snapshot plus
  purge.
- **D26c decided:** the node gateway is inside each served tenant's
  trust domain (analyst G-entry mirroring I-O3), on condition that the
  key cache is mlocked and excluded from core dumps.
- **D28e decided:** until holds are durable, `SetRetentionHold` refuses.
  Durable holds are built next: a `cluster_control` command, checked on
  both reclaim paths (scrub and the delete-path `delete_distributed`).
- **D29f decided:** the OU strings are the ADR-025 role names,
  `sre-on-call` and `sre-incident-response` (a one-line ADR-025
  clarification), each with an explicit closed RPC table, no prefix
  matching.

### Review defects fixed: forged audit actor, drain pNFS recall (2026-12-18)

- **Forged actor (ADR-057 gate 1, finding 3).** The I-N6 drain, refusal
  and cancel records took their actor from the request body.
  - `http_admin_actor` now sets the actor from the authenticated
    credential: `http-admin-token` (the HTTP admin surface authenticates
    one shared token), or `unauthenticated` when admin auth is off.
  - A name in the body is kept in the description as
    `operator claimed: "…", unverified`.
  - Tests: unit test `a_claimed_operator_name_is_not_the_audit_actor`.
    The I-N3 scenario gains "no lifecycle audit record names the claimed
    operator "ops" as its actor". It passes; with the body name restored
    as the actor it fails. Killed.
  - Not changed: `storage_admin.rs`'s hardcoded `storage-admin-rpc`
    actor (finding 4).
- **Drain-time pNFS recall (ADR-038; the D28l finding).** The only
  producer of the drain event was the dead orchestrator.
  - Now the `SetNodeDraining` apply hook, which runs on every node, calls
    `PnfsDrainRecall::on_drain`. That recalls this node's MDS layouts
    naming the draining node's DS, using a node-id → DS-address map built
    like `compute_storage_ds_addrs`.
  - Test: `a_drain_recalls_the_layouts_naming_the_node` drives the real
    apply hook. A replicated drain of node 2 recalls the layout striped
    over it, and a cancel recalls nothing. With the hook skipping the
    recall it fails. Killed.
  - Not covered by a test: the runtime attach (pNFS-enabled multi-node
    clusters only). The `@library` pNFS drain scenario still calls
    `recall_for_node` directly (D28l).
- **Not fixed: `PersistentAuditStore`'s discarded write errors.** The
  store has no caller outside its own file, so a fix would change
  nothing that ships. The fix belongs to D29a: a fallible `AuditOps` and
  ADR-009's Raft audit store.

### D28e interim built: retention holds refused (2026-12-18)

- Per the owner's D28e decision, `ControlService.SetRetentionHold`, the
  only production entry that sets a hold, now answers
  `FAILED_PRECONDITION` naming D28e. A hold is no longer accepted that
  the cluster cannot honour: `RetentionStore` is per-process memory, and
  neither reclaim path consults it.
- Test: `a_retention_hold_is_refused_until_holds_are_durable`. It fails
  if the accept path is restored.
- Unchanged: the chunk store's per-chunk `set_retention_hold`, driven by
  `@library` BDD steps only, and `ReleaseRetentionHold`, which has
  nothing to release.
- Next by the owner's decision: durable holds, a `cluster_control`
  command checked on both reclaim paths.
- **New security finding, recorded, not changed.**
  `kiseki-control::grpc::authz::require_admin` takes the caller's role
  from the `x-kiseki-role` request header, and a request with no header
  is treated as cluster admin ("dev mode"). Any client that reaches
  `ControlService` can claim cluster admin. This sits under ADR-025's
  authorization model and I-Auth4. It is an escalation candidate
  alongside the shred finding.

### ControlService authorization from the certificate (2026-12-18)

- **Defect** (found while building D28e): `kiseki-control`'s
  `require_admin` read the caller's role from an `x-kiseki-role`
  request header, and a missing header meant cluster admin. Nothing in
  the server set the header, so every `ControlService` caller was a
  cluster admin. That covered holds, quotas, compliance tags, federation
  peers and maintenance mode.
- **Fix, per ADR-025 §"Authorization model"** (admin authority is an
  mTLS certificate with the admin OU; no new decision needed):
  - `extract_role` reads only `AuthenticatedRole` from the request
    extensions, which a client cannot set. A request without one is
    `Unknown` and admin-only methods refuse it.
  - The server wraps `ControlService` in an interceptor:
    - with TLS, `control_tls_interceptor` takes the role from the client
      certificate (`control_role_for`: admin OU → cluster admin, any
      other certificate → tenant-level, none → unknown);
    - without TLS, the development profile,
      `control_plaintext_interceptor` marks callers cluster admin
      explicitly, as `StorageAdminService` runs unchecked there.
- **Tests:**
  - `a_role_header_or_no_role_is_not_an_admin` fails against the old
    header logic.
  - `control_role_comes_from_the_certificate` uses real certificates.
    With every certificate made an admin it fails: killed.
- **Not changed:**
  - Tenant-scoped methods still accept any certificate; checking that a
    tenant acts only on its own org is separate (I-T4).
  - The plaintext profile still grants admin. It is the development
    profile, and TLS is not yet mandatory in production (an open
    question from the D29 review).

### D28e build: durable holds, design (2026-12-18)

- **Settled by ADR-051 rev 2 interim Alternative C and the owner's D28e
  answer.** While any hold is active anywhere, no chunk data is
  reclaimed on either path. No new decision is needed.
- **Why not per-tenant:** the orphan scrub cannot tell a fragment's
  tenant. Its oracle is fixed to one shard and tenant (gate-1 finding),
  so a tenant-scoped check cannot be enforced there.
- **Build:**
  - `cluster_control` commands `SetRetentionHold { hold_id, scope,
    at_ms }` and `ReleaseRetentionHold { hold_id }`. The holds are kept in
    the control-plane state and snapshot. The scope is stored as
    org or namespace, which fixes the org-in-namespace-field bug.
  - The apply hook keeps a per-node active-hold count, so the reclaim
    check is a cheap, synchronous read of replicated state.
  - A `ReclaimFence` is consulted by the gateway's delete-path
    `delete_distributed` and by the orphan scrub. While a hold is
    active, the fragment is kept.
  - `ControlService.SetRetentionHold` submits through an injected hold
    registry. Where none is wired (single node, no control-plane Raft)
    it keeps refusing (the D28e interim).
- **Out of scope:** namespace-precise reclaim (ADR-051 §1 `released_by`)
  and the hold-before-shred order (D26a).
- **Refined after reading the code (same day):**
  - **Five reclaim paths, one choke point.** Chunk data is physically
    removed by: the gateway delete-path `delete_distributed` (and
    `slab_store.rs`), the peers' `DeleteFragment` handler, the orphan
    scrub's `LocalChunkDeleter`, the periodic local `gc()` sweep, and the
    test-knob HTTP delete. All of them end in the node's local store
    (`SyncBridge`) through `delete_fragment` or `gc`. The fence sits
    there, so no path can bypass it. `delete_chunk_force` (the
    `KISEKI_ENABLE_TEST_KNOBS` fault injector, which simulates disk loss)
    is not fenced.
  - **Consistency.** A hold is acked only after every voter has matched
    it (`submit_and_wait_for_voters`, as `CreateNamespace` does). Each
    node's fence is closed at boot. It is open only while the node knows
    the current leader, its `committed` log id is from the current term,
    and it has applied through `committed`. Every hold committed before
    that point is then applied locally. A restart, an election or a lag
    closes the fence. A partitioned node whose metrics look current can
    still miss a hold, but that hold's RPC timed out and was not acked.
    "Acked ⇒ honoured" holds.
  - **TTL.** `ttl_seconds` is recorded, but a hold stays active until
    released. Over-enforcing is permitted (ADR-051 rev 2 decision 4).
    Automatic expiry is owed.
  - **Single node, no control-plane Raft:** the fence stays open and
    `SetRetentionHold` keeps refusing.
- **Built (same day):**
  - `kiseki-chunk::ReclaimFence`, consulted by `SyncBridge::gc` (frees
    nothing) and `SyncBridge::delete_fragment` (`RetentionHoldActive`).
  - Control-plane commands `SetRetentionHold` and
    `ReleaseRetentionHold`; `retention_holds` in the state and the
    snapshot (`serde(default)`, so older snapshots decode with none).
    The state machine sets the fence's hold count after every apply
    batch and every snapshot install.
  - `OpenRaftControlStore::spawn_reclaim_fence_watch` sets the catch-up
    flag from the Raft metrics.
  - `kiseki-control::RetentionHoldRegistry`, implemented by
    `ControlRaftHoldRegistry`. It submits on the control leader with
    `submit_and_wait_for_voters`. A follower answers `Unavailable` and
    names the leader. Forwarding to the leader is owed.
  - ControlService records holds through the registry and refuses
    without one.
- **Tests:**
  - Unit tests: the fence's states; a fenced `SyncBridge`; holds as
    replicated state (idempotent apply, snapshot round trip, a pre-hold
    snapshot decodes, the fence follows an install); the catch-up
    truth table; the RPC routed to the registry and refused without one.
  - Scenario "No node reclaims a deleted chunk while a retention hold is
    in force (I-C2b)" (`chunk-storage.feature`, 3 nodes, GC every
    second). It passes. Two mutants were run by hand, both killed at
    "every node still holds the chunk":
    - `SyncBridge` ignores the fence: every node reclaimed, so the
      delete fan-out does remove peer copies and the fence stops it;
    - apply does not tell the fence.
  - The scenario's last step is its control: after release, node-1's GC
    reclaims the chunk.
- **Not exercised by the scenario:**
  - The orphan scrub path. It reaches the same `delete_fragment`, so the
    fence covers it structurally, but no test runs the scrub under a
    hold.
  - A restart under a hold (the catch-up gate).
  - A partitioned node.
- **I-C2b: UNBUILT → WIRED (2026-12-18).** `verification/run-mutant.sh
  I-C2b` reports KILLED (the store ignores the fence). The gate now reads
  23 UNBUILT, 13 WIRED, 9 ENFORCED, with 21 lemmas carrying a tagged
  scenario. The 2026-12-15 retention-hold escalation is resolved for the
  interim rule.
- **Flake seen (2026-12-18):** `kiseki-log`
  `raft::test_cluster::tests::membership_add_refused_once_delta_log_pruned`
  failed once under a full `make` with `ForwardToLeader`: leadership
  moved during the test (8 s under load, 0.7 s alone). It passed 5/5
  alone, and kiseki-log is untouched on this branch. The test assumes
  a stable leader; making it follow the leader is owed.

### D28k build: drain evacuates chunks, design (2026-12-19)

- **Decided by the owner (D28k, 2026-12-18):** drain moves a node's chunk
  data off it before the node is evicted. Read today (*checked*): drain
  moves only Raft slots. The evictor evicts once no shard lists the node
  as voter or learner. `EvacuateDevice` registers a progress handle and
  copies nothing.
- **What the code does today (*checked*):**
  - Every chunk's placement is `pick_placement(chunk, all raft peers,
    copies)`, recorded in `cluster_chunk_state` of the shard its delta
    routes to.
  - No log command ever rewrites a recorded placement.
  - EC reads and writes recompute placement from the static
    `cluster_nodes` list. Replication reads try every peer.
  - The scrub reads shard 1 only (an existing gap, not widened here).
- **Spec (analyst, same turn):**
  - I-N5 gains a chunk clause: no live chunk's recorded placement names
    the node.
  - I-N4's refusal extends to chunk width: a drain is refused when fewer
    than `copies` nodes would remain neither draining nor evicted. This
    follows from D28k plus I-N4's fail-at-submission rule, so it needs no
    new decision. On 6 nodes, EC 4+2 needs all six, so draining one is
    refused. The #342 scenario moves to 7 nodes.
- **Build:**
  1. Log command `RelocateChunkFragment { tenant, chunk, slot, from, to
     }`. It is a compare-and-set: it applies only if `placement[slot] ==
     from` and the row is not tombstoned. The row is marked `relocated`
     (`serde(default)`).
  2. A per-node `PlacementOverrides` index (chunk → placement). The log
     state machine fills it when it applies a relocation, and rebuilds it
     from `relocated` rows on a snapshot install. `ClusteredChunkStore`'s
     EC read and write paths consult it before `pick_placement`.
  3. A chunk evacuation driver on each shard leader. Each tick it takes a
     bounded batch of rows whose placement names a draining node. For
     each: pick the replacement, the highest-ranked node that is neither
     draining, evicted, nor already in the placement. Copy slot i
     (`Repairer::repair`, or `repair_ec` with missing `(to, i)`), confirm
     `to` holds it, then propose the relocation.
  4. The evictor also requires that no non-tombstoned row in any shard
     names the node.
  5. Drain admission refuses below chunk width (the I-N4 extension).
- **Not covered by this design:**
  - New writes during a drain still place on the draining node. The
    driver then moves those chunks too, so the drain converges unless
    writes outpace it, in which case the drain timeout aborts it.
    Excluding draining nodes from new placements needs a dynamic node
    set shared by gateway and chunk store; owed.
  - Tombstoned rows are not moved. A tombstoned chunk kept by a
    retention hold loses its evicted copy.
  - Two tenants' rows for one chunk id are moved independently. They
    agree on the target unless the draining set changes between the two
    moves.
- **Built (2026-12-19):**
  - `LogCommand::RelocateChunkFragment`, a compare-and-set on one slot;
    `ClusterChunkStateEntry.relocated` (`serde(default)`).
  - `kiseki_common::placement_overrides::PlacementOverrides`. The shard
    state machine fills it on apply and on snapshot install. It is
    attached to every shard group (`RaftShardStore::with_placement_overrides`),
    with a backfill for log replay at boot. `ClusteredChunkStore` EC read
    and write consult it.
  - `drain_driver::spawn_chunk_evacuator`. On each shard it leads, and
    only if it is not draining itself, a node moves up to 16 slots per
    tick: it picks the target (`plan_relocation`), copies the slot (30 s
    timeout), confirms the target holds it, then commits the relocation.
    The repairer has a loopback peer to the local fabric listener, so the
    local node can be a source or target.
  - The evictor also requires `!any_chunk_names` over every shard.
  - `api_drain` refuses below `max(RF, copies)`.
  - `admin/chunk/{id}` reports `fragment0_bytes`: what `GetFragment(0)`
    serves.
- **Two existing bugs found by the scenario and fixed:**
  - `FabricRepairer::repair_ec` wrote the rebuilt fragment with a zeroed
    auth tag and nonce. The EC read takes crypto fields from the first
    peer to answer, so reads after an EC repair could fail AES-GCM. The
    scrub's EC repair had the same defect. The repaired fragment now
    carries the source's crypto fields; the unit test asserts it.
  - The node that writes an EC chunk keeps a dataless dedup record
    (`register_ec_chunk`). A `PutFragment(0)` to that node was absorbed as
    a refcount bump, and `GetFragment(0)` then served an empty envelope.
    Reads failed `EmptyShard` when a relocation sent slot 0 to the
    writer. The fabric server now stores fragment 0 as a fragment in that
    case; a unit test fails without the fix.
  - Still open (*checked*, not fixed): `HasFragment(0)` and the oracle's
    local probe answer "present" for that dataless record, so the scrub
    and the evacuator's post-copy check can be told a fragment is there
    when it is not. The relocation path no longer depends on that answer
    being true for the writer, since the copy now stores the bytes.
- **Tests:**
  - Unit tests: relocation CAS, index and snapshot
    (`relocation_moves_one_slot_and_feeds_the_placement_index`);
    `plan_relocation`; `chunks_name`; the overrides index; the repair
    crypto fields; fragment 0 onto an EC writer record.
  - `multi-node-raft.feature` #342 moves to 7 nodes and adds "every chunk
    of the objects has all 6 fragments on nodes other than node-2". It
    passed 4 of 4 runs (24–26 relocations each). The abort scenario moves
    to 7 nodes. A new scenario refuses a 6-node EC 4+2 drain (RF=6).
  - Mutants, by hand: no evacuator, **killed** (node-2 never evicted). No
    chunk check in the evictor, **survived**: evacuation finishes before
    the voter removals, so the scenario cannot see the order. Only
    `chunks_name`'s unit test holds it.
- **Not covered:** new writes during a drain still place on the draining
  node (see design); tombstoned rows are not moved; `HasFragment(0)` as
  above; an evicted node still serves (D28k exit, owed); the scrub still
  reads shard 1 only.
- **Wire format:** `RelocateChunkFragment` is `LogCommand` variant 11,
  appended after `IncorporateIntents`. The first build inserted it
  mid-enum; `logcommand_postcard_discriminants_are_stable` failed under
  `make`, so it was moved and its index pinned.
- **Checks run (2026-12-19):** `make` rc=0 (2865 + 125 tests, 252 smoke
  scenarios, every gate). All 12 drain scenarios pass on the final binary.
  Tier 2 not yet run.
- **Flakes seen, not on this branch's crates:**
  - `kiseki-raft` `fsync_coalescer::tests::batch_cap_triggers_immediate_drain`
    failed once under `make` and passed alone.
  - `kiseki-raft` `durability_barrier_dominates_the_cost_of_an_append`
    (`fsync_isolation.rs:340`) failed #400's CI Tier 1 at 7.4x against its
    > 10x bound and passed on rerun. Both are host-timing tests in Tier 1;
    owed: demote to the slow tier or widen their bounds.

**Merged (2026-12-19):** PR #401, `282dd001`. Every required check
passed; Tier 2 run 50466239194 ran 402 scenarios, all passing, at the
first attempt.

### D26a build: break-glass shred, design (2026-12-19)

- **Decided by the owner (D26a, 2026-12-18):** the tenant admin shreds.
  A cluster admin may shred as break-glass. With the tenant admin's
  acknowledgement it runs at once. Without it, it needs a mandatory
  reason, a second cluster admin's approval and a 24 h window in which the
  tenant admin can object, and it is audited as a force override.
  `ShredTenantKeys` stops admitting plain `fabric` certificates.
- **What the code does today (*checked*):**
  - The keyserver's `TenantKeyStoreService.ShredTenantKeys` admits any
    `fabric` certificate (`require_fabric`, `tenant_grpc.rs`). Its only
    callers are tests (the I-K15 BDD fixture shreds as storage node 1).
  - The HTTP `POST /admin/keys/shred` on a storage node destroys nothing.
    It appends a `crypto_shred_force_override_event` and says the
    tenant-side KMS is authoritative. An I-A2 scenario uses it as an
    audit emitter.
  - The tenant key group is its own Raft group inside `kiseki-keyserver`
    (`TenantKeyGroup`, `KeyCommand`), the only place tenant KEKs live.
  - A tenant certificate names its tenant: OU, or the I-NG21 SPIFFE SAN
    `spiffe://kiseki/tenant/<org_id>` (`tcp_tls.rs` extractors). An admin
    certificate has OU=admin, identity `CN=…` (`roles::admin_identity`).
- **Where the pending shred lives (decided, architect):** in the tenant
  key group's Raft state, beside the keys. The control-plane Raft was the
  alternative (D28e holds live there), but then the keyserver would have
  to trust whoever relays "approved" to it, and one compromised node or
  admin could skip the second approval. Kept with the keys, no caller but
  the keyserver's own state machine decides that a break-glass shred may
  run.
- **Build:**
  1. `ShredTenantKeys` admits only a tenant certificate whose tenant is
     the request's tenant. `fabric`, admin and other tenants' certificates
     get `PERMISSION_DENIED`. This is the tenant admin's own shred.
  2. Break-glass RPCs on `TenantKeyStoreService`, each a `KeyCommand`
     (appended after the existing variants):
     - `ProposeTenantShred(tenant, reason)`: admin certificate; a
       non-empty reason is required. Records proposer and time; returns an
       id.
     - `ApproveTenantShred(id)`: admin certificate other than the
       proposer's.
     - `RespondTenantShred(id, ack | object, note)`: tenant certificate of
       that tenant.
     - `ExecuteTenantShred(id)`: admin certificate. Shreds only if the
       request is acknowledged, or approved by a second admin with the
       window elapsed and no objection. An objection is terminal.
  3. The decision is one pure function, `break_glass_shred_ready(state,
     now_ms, window_ms)`, unit-tested on every branch. The apply arm
     re-checks it, so a stale leader cannot run a shred that became
     ineligible.
  4. The window is a keyserver setting, default 24 h. A shorter value is
     accepted and logged at warn on boot; tests use seconds.
  5. Audit: proposal, approval, response, refusal and execution are
     audit events; an unacknowledged execution is a force override.
- **Owed, out of scope here:**
  - **D26a-i:** ADR-010's hold-before-shred check needs the tenant's
    compliance tags and hold status, which live in the control-plane
    Raft, not the keyserver.
  - **D26a-ii:** `ControlService` treats every non-admin certificate as a
    tenant admin, so a tenant workload certificate can also acknowledge
    or shred. The specs have no separate tenant-admin credential (I-Auth4
    covers cluster admins only); analyst owed.
  - **D26a-iii:** the HTTP admin shred records a force-override shred
    that destroys nothing. It should stop calling itself a shred; the I-A2
    scenario needs another emitter first.
  - **D26a-iv:** whether a window below 24 h should be refused outright.

### D26a build: break-glass shred, built (2026-12-19)

- **Built:**
  - `roles::tenant_identity` (`kiseki-transport`) reads a tenant from a
    certificate's single `spiffe://kiseki/tenant/<uuid>` SAN, using the
    verified `tenant_san_count_unique`. It returns `None` for the admin
    OU, any `spiffe://cluster/…` role URI, two tenant SANs, a workload
    path or a non-UUID id.
  - `ShredTenantKeys` admits only the tenant's own certificate. `fabric`
    no longer passes.
  - `break_glass.rs` holds `BreakGlassShred` and `break_glass_shred_ready`,
    the one place the rule is decided.
  - Four `KeyCommand`s were appended after `ShredTenant`: `Propose`,
    `Approve`, `Respond`, `ExecuteTenantShred`. Execute re-checks
    readiness in apply, at the time the leader stamped. Requests are kept
    in the snapshot (`serde(default)`).
  - Four RPCs on `TenantKeyStoreService`.
  - `KISEKI_KEYSERVER_SHRED_WINDOW_SECS` (default 24 h). A value under
    24 h is logged at warn on boot.
  - Audit records use the `kiseki_audit` tracing target. The keyserver has
    no audit-log sink (D29c), so they are not in the audit log; owed with
    D29c.
- **Tests:**
  - Unit tests on every readiness branch, plus `tenant_identity`'s
    accept and refuse cases.
  - `keyserver_binary.rs`
    `break_glass_shred_needs_the_tenant_or_a_second_admin_and_the_window`
    runs against the binary.
  - BDD scenario "Only the tenant shreds itself; a break-glass shred
    needs the tenant or a second admin and the window (D26a)"
    (`key-management.feature`, `@integration`, 24 steps pass).
  - The I-K15 fixture now shreds with the tenant's own certificate.
- **Mutants, each KILLED by the binary test:**
  - the proposer may approve;
  - a tenant may shred another tenant;
  - the window is ignored (the unit tests fail too).
- **Found, not fixed:**
  - `kiseki-transport`'s `tcp_tls` extracts a tenant from
    `spiffe://cluster/org/<id>` and from any OU (v5-hashing a non-UUID
    OU). That contradicts I-Auth3 and I-NG21 (`spiffe://kiseki/tenant/
    <org_id>`). The code is wrong. It predates this work.
- **Owed, beyond D26a-i to -iv above:**
  - **D26a-v (analyst):** no invariant states who may shred. I-T4 bars
    cluster-admin *access* without tenant approval; a shred reveals
    nothing, so it is not access, and I-T4 is not amended. D26a still
    needs its own invariant and lemma-index role.
  - `kiseki-admin` has no break-glass commands; the steps are RPCs only.

**Merged (2026-12-19):** PR #402, `90fea8e8`. Every required check
passed. Tier 2 run 50479766435: the full BDD suite ran 403 scenarios,
all passing. The slow unit job failed once on the known
`gateway_put_serializes_on_the_journal_mutex` flake (kiseki-composition,
untouched by the PR) and passed on `gh run rerun --failed`.

### D29f build: SRE roles on StorageAdminService, design (2026-12-19)

- **Decided by the owner (D29f, 2026-12-18):** the OU strings are
  ADR-025 §H5's role names, `sre-on-call` and `sre-incident-response`.
  Each role gets an explicit, closed RPC table with no prefix matching.
  ADR-025 gains a one-line clarification.
- **What the code does today (*checked*):**
  - `admin_interceptor` (`kiseki-server/src/storage_admin.rs`) admits
    only an OU=admin certificate, so an SRE certificate is refused.
  - A tonic interceptor never sees the method being called, so a
    per-RPC table cannot be checked there.
  - `kiseki-control`'s `AdminRole::Sre` belongs to the in-memory library
    model behind the `@library` scenarios. No production path uses it.
- **Spec (ADR-025 §H5):**
  - `sre-on-call`: read-only, meaning List*, Get*, Status and Health
    streams.
  - `sre-incident-response`: the on-call table plus TriggerScrub and
    RepairChunk.
  - `cluster-admin`: everything.
- **Build:**
  1. `roles::admin_role(cert)` (`kiseki-transport`) returns `(role,
     "CN=…")`. The certificate must carry exactly one of the three role
     OUs; one carrying two is refused, so no certificate holds two roles.
     `admin_identity` becomes `admin_role == ClusterAdmin`.
  2. The closed tables, written out by RPC name:
     - **On-call:** ListDevices, GetDevice, ListPools, GetPool,
       GetTuningParams, ClusterStatus, PoolStatus, DeviceHealth, IOStats,
       ListShards, GetShard, ListRepairs.
     - **Incident response:** the on-call table plus TriggerScrub and
       RepairChunk.
     - Every other RPC is cluster-admin only, including any RPC added
       later.
     - A unit test parses `storage_admin.proto`. It fails if a table
       names an RPC the service lacks, so a table cannot drift from the
       proto.
  3. A tower wrapper around the service replaces the interceptor. It
     reads the method from the request path, checks the certificate's
     role against the table, and records the caller's identity, role
     included, for the I-A6 audit.
  4. A BDD scenario on the existing 1-node mTLS cluster covers both
     roles:
     - an on-call certificate reads ClusterStatus;
     - its SetTuningParams and TriggerScrub get PERMISSION_DENIED;
     - an incident-response certificate gets past authorization on
       TriggerScrub.
- **Out of scope:** the HTTP admin surface (`web/`) authenticates with a
  token, not a certificate, so the SRE roles do not apply to it.

### D29f build: SRE roles on StorageAdminService, built (2026-12-19)

- **Built:**
  - `roles::admin_role` and `AdminRole` (`kiseki-transport`): exactly one
    of `admin`, `sre-on-call`, `sre-incident-response` (exact match).
    `admin_identity` now means `ClusterAdmin` only.
  - `SRE_ON_CALL_RPCS` and `SRE_INCIDENT_RESPONSE_EXTRA_RPCS`,
    `role_may_call`, and `authorize` (`kiseki-server/src/storage_admin.rs`).
  - `StorageAdminAuthz` replaces `admin_interceptor`. It reads the RPC
    from the path and records `CN=<cn>` for an admin, `CN=<cn> (<role>)`
    for an SRE.
  - ADR-025 §H5 gained the clarifying sentence; the `docs/` mirror was
    synced.
- **Tests:**
  - `sre_tables_name_only_rpcs_the_service_has` parses
    `storage_admin.proto` and checks every RPC against §H5's wording.
  - `authorize_admits_each_role_on_its_table_only`.
  - `exactly_one_role_ou_names_an_admin_role` (transport). rcgen keeps
    one OU per subject, so the two-OU refusal is not exercised by a test.
  - BDD "SRE certificates reach only their role's StorageAdminService
    RPCs (D29f)" (`authentication.feature`, 8 steps pass). The existing
    I-A6 tuning scenario still passes.
- **Mutants, both KILLED:**
  - TriggerScrub added to the on-call table: both unit tests fail.
  - The guard not installed under TLS: the BDD scenario fails at the
    on-call refusal step.
- **Found, not fixed:** `control_role_for` (ControlService) treats every
  non-admin certificate as a tenant admin, SRE certificates included.
  This is part of D26a-ii.

**Merged (2026-12-19):** PR #403, `66285da6`. Every required check
passed. Tier 2 run 50483822213 ran 404 scenarios, all passing, at the
first attempt.

### D26b, D26c, D29b: analyst entries (2026-12-19)

- **G41a (D26b):** the (N) shred line covers live nodes and rejoining
  nodes. Physical media remanence and pre-shred backups are outside the
  theorem. Added to the prose under (N) and to §8 *Assumed*; the formula
  is unchanged. Enforcement (per-tenant erasable record keys, #362) is
  still Phase 26 step 8.
- **G41b (D26c):** I-O3 is amended. The node gateway is inside the trust
  domain of each tenant it serves, on condition that its tenant key cache
  is locked in memory and excluded from core dumps. Checked today:
  - `kiseki-crypto`'s `SystemMasterKey` mlocks its page (best-effort).
  - The tenant keys the gateway caches (`TenantKeys`, `Zeroizing` only)
    are not mlocked.
  - `kiseki-server`'s `integrity::disable_core_dumps` and
    `lock_memory_pages` have no caller.
  - **Owed (D26c build):** mlock and `MADV_DONTDUMP` the tenant key
    cache, and disable core dumps at boot. Also owed: what a node does
    when mlock fails.
- **G41c (D29b):** recorded as decided and not yet amended. The Lean
  change (a *deferred* data-plane class: route (a) owed from `δ_A`, a
  crash gap allowed except for backpressure tenants, no aggregate) is the
  next spec PR. Until it lands, data-plane audit must stay synchronous.
- **Gates run:** `theorem-sync`, `lemma-index` and
  `invariant-attribution` all pass.

**Merged (2026-12-19):** PR #404, `507a7afc` (G41a–c). Every required
check passed.

### D29b amendment: the data-plane audit class is deferred (2026-12-19)

- **Spec (G41c resolved):**
  - §4 (A) route (a) now reads "for a deferred class, owed only from δ_A
    after e", and route (d)'s crash gap covers "a windowed or deferred
    class".
  - A new paragraph, "Deferred classes", gives the rule: route (a) only,
    owed from `δ_A`, no aggregate, a crash gap never for a tenant in
    backpressure mode.
  - The E_sec data-plane row is marked **deferred**, "(a) within `δ_A`".
  - The I-NG7 row gains a sentence saying so.
- **Lean:**
  - `Cls.deferred` (data-plane only) and `Cls.late` (windowed or deferred).
  - `Exec.due` and `Exec.windowLost` key on `late`.
  - `DeferredRecorded` and `deferred_of_recorded`, which turns route (a)
    by the next step plus an audit log that only grows into the deferred
    form. Both live in the generator's preamble (`gen_lemmas.py`).
  - `I_NG7 := DeferredRecorded E .dataPlane`.
  - `recorded_all` drops `hNG7`. `clause_A` handles the data-plane case
    from `hNG7`.
  - The reference meets I-NG7 through `deferred_of_recorded`.
  - `bridge_I_NG7` now proves the deferred form from
    `recorded_dataPlane` (the old proof) plus the map's growing audit log.
- **Checks:**
  - `make verify-lean` rc=0: 24/24 Anneal units; 152 declarations
    audited, 0 sorryAx, axioms ⊆ {propext, Quot.sound}; nanoda replay
    passed.
  - Receipt churn discarded after confirming no `sha256`, `selected` or
    taint field moved.
  - `theorem-sync`, `lemma-index`, `kernel-bridge-sync` and
    `invariant-attribution` pass.
- **What this permits:** data-plane code may acknowledge a request before
  its audit record is durable, provided the record lands within `δ_A`.
  The exception is a tenant in backpressure mode, whose records must
  survive a crash. No code relies on this yet.

**Merged (2026-12-19):** PR #405, `f3472e33` (D29b). Every required
check passed.

### D26c build: the gateway's key cache is locked and dump-excluded (2026-12-19)

- **`kiseki_crypto::LockedSecret32`** (new, `keys.rs`): 32 bytes on the
  heap, `mlock`ed and `MADV_DONTDUMP` at their own address, zeroed then
  unlocked on drop.
  - If `mlock` fails, the process logs one warning
    (`warn_mlock_failed`).
  - `SystemMasterKey` and `TenantKek` now hold one.
- **Bug fixed on the way.** Both types used to lock their inline field and
  were then returned by value. The locked range was a dead stack slot, so
  no master key or KEK was ever locked or excluded from dumps.
  - The test `the_key_stays_where_it_was_locked_when_its_owner_moves`
    pins the address.
  - That this test fails on the old layout is argued, not run.
- **Gateway:** `TenantKeyMaterial` holds its KEKs and root as
  `LockedSecret32`. `mlocked()` reports whether all of them took.
- **Boot:** `kiseki-server` `main` calls `integrity::disable_core_dumps`
  after tracing starts, and warns on failure.
  - `lock_memory_pages` (`mlockall`) is still not called. Locking every
    page of a storage server is not what D26c asked for.
- **Test:** the scenario "The running server writes no core dump (I-O3,
  D26c)" in `server-harness-smoke.feature` reads the spawned server's
  `/proc/<pid>/limits`.
  - Mutant, with the boot call replaced by `Ok(())`: the scenario fails
    with `unlimited unlimited`. Killed.
  - `a_reported_lock_is_visible_to_the_kernel` checks that `mlocked()`
    matches `VmLck`.
- **Owed — D26c-i:** what to do when `mlock` fails. Today the server
  warns and still caches. The alternative is to refuse to cache, which
  means refusing to serve. Not decided.
- **Unreachable steps:** `operational.rs`'s "no core dump is generated"
  and "key material in mlock'd pages…" steps check nothing about a server.
  No scenario uses them. Left as they are.

**Merged (2026-12-19):** PR #406, `69b1cca2` (D26c). Every required
check passed.

### D26a-ii: ControlService checks every caller (2026-12-19)

- **Found.** Nine `ControlService` methods checked no role, so any
  certificate the cluster CA signed could call them: a tenant workload's,
  an SRE's, a node's. The nine are `create_organization`,
  `list_organizations`, `create_project`, `create_workload`,
  `get_organization`, `create_namespace`, `request_access`,
  `approve_access` and `deny_access`.
  - Anyone could therefore approve a cluster admin's access to any
    tenant, the cluster admin included (I-T4).
  - `control_role_for` also mapped every non-admin certificate, SRE
    included, to `TenantAdmin` of no particular tenant.
- **Roles.** `CallerRole::TenantAdmin` is replaced by `Tenant(OrgId)`,
  read from the single canonical tenant SAN (`roles::tenant_identity`,
  I-NG21), and by `Sre`. Any other certificate is `Unknown`.
- **Rules**, from `api-contracts.md`'s Control Plane table and I-T4:
  - Cluster admin only: create and list organizations, `RequestAccess`.
  - Cluster admin or the org's own tenant: create project, workload and
    namespace, `GetOrganization`.
  - The target tenant only: `ApproveAccess` and `DenyAccess`. The cluster
    admin is refused.
  - The helpers are `authz::require_admin_or_tenant`, `require_tenant`
    and `check_tenant`.
- **Tests:**
  - `authz::tenant_methods_admit_only_their_tenant`.
  - `control_service::role_tests::each_control_method_admits_only_its_callers`,
    which drives the handlers.
  - `control_role_comes_from_the_certificate`, updated.
  - Mutant: `approve_access` without its check fails with "the cluster
    admin approved its own access". Killed.
  - No BDD scenario. No acceptance step drives `ControlService` over
    gRPC; those steps run against in-memory stores.
- **Still owed:**
  - **D26a-ii proper:** how a tenant-admin certificate differs from a
    workload certificate. ADR-025 §"Authorization" says "mTLS OU = tenant
    ID", but I-NG21 and I-Auth3 make the SAN the tenant identity, and
    specs win. The ADR line is stale and needs an architect
    clarification.
  - `request_access` stores the client-supplied `requester` field, not
    the admin identity from the certificate.
  - `ListFlavors` and `MatchFlavor` are cluster-admin-only in code, but
    `api-contracts.md` lists the caller as Tenant Admin.
  - `GetOrganization` by the cluster admin may be tenant config under
    I-T4. Left allowed, as provisioning reads it.

**Merged (2026-12-19):** PR #407, `91bfa13a` (D26a-ii). Every required
check passed.

### `tcp_tls` reads the tenant from the canonical SAN only (2026-12-19)

- **Found** (recorded at D26a, fixed here). `extract_peer_identity` took
  a peer's tenant from:
  1. the first OU, v5-hashing a non-UUID OU;
  2. then `spiffe://cluster/org/<id>`;
  3. then a v5 hash of the certificate fingerprint.

  So every certificate named some tenant, a node's or an admin's
  included. That contradicts I-Auth3 and I-NG21. `validate_tenant_cert`
  matched tenants by OU.
- **Exposure:** latent. `TcpTlsTransport` has no production caller; only
  `kiseki-transport`'s own tests use it, and nothing reads
  `PeerIdentity.org_id` outside them.
- **Fix:**
  - `PeerIdentity.org_id` is now `Option<OrgId>`, filled by
    `roles::tenant_identity`: exactly one canonical
    `spiffe://kiseki/tenant/<uuid>` SAN.
  - The verbs, CXI, selector and pool code invented a nil tenant; it now
    reports `None`.
  - `validate_tenant_cert`, which had no caller, is deleted along with
    its three unit tests.
- **Test:** `tls_handshake.rs`
  `only_the_canonical_tenant_san_names_the_peer_tenant`, over real mTLS
  handshakes:
  - an OU-only certificate gives `None`;
  - the legacy `cluster/org` SAN gives `None`;
  - the canonical SAN gives that tenant.
- `kiseki-transport` tests pass. `cargo check --features cxi,verbs`
  passes.

**Merged (2026-12-19):** PR #408, `cda0d25b`. Every required check
passed.

### D28k exit: an evicted node exits (2026-12-19)

- **Rule:** ADR-035's table says an Evicted node serves no traffic. The
  2026-12-18 architect pass recommended that the node exit once its
  eviction is durable, and that boot check for it. The owner accepted the
  reviewed drain items.
- **Built:** `drain_driver::spawn_self_eviction_watch`, started in
  `runtime.rs` right after the control-plane store comes up.
  - Every 500 ms it checks whether this node's id is in the replicated
    `evicted_nodes`. If so, it logs at warn and calls
    `std::process::exit(0)`.
  - The eviction is a committed control-plane entry in the node's own
    log. A restarted evicted node replays it and exits again, so the same
    watch is the boot check.
  - Status 0 because eviction is the intended end of a node: a supervisor
    set to restart on failure leaves it down.
- **Test:** the #342 drain scenario gains "node-2's server process exits
  on its own".
  - It passed 2 of 2 runs. All 19 drain-related scenarios pass
    (167 steps).
  - Mutant, watcher not spawned: the scenario fails with "node-2 still
    running 30s after its eviction". Killed.
- **Harness changes:**
  - `NodeHandle::has_exited` reads `/proc/<pid>/stat` and does not reap.
  - `ClusterHarness::running_nodes` and `node_mut` are new.
  - `Drop` no longer signals a pid it has already reaped.
  - The audit-reading steps skip exited nodes.
- **Not covered:**
  - The restart path, where a restarted evicted node exits at boot. It is
    argued from log replay, not run.
  - Front doors may answer in the window between boot and replay. A
    restarted evicted node is an operator error, so this window is
    accepted, not closed.
  - If the drained node leads the control plane when it is evicted, it
    records the I-N6 Evicted event itself and then exits. Whether that
    record survives depends on audit replication, which is not checked
    here.

**Merged (2026-12-19):** PR #409 (D28k exit). Every required check
passed.

### Tier 1 timing flakes (2026-12-19)

- **`kiseki-raft` `batch_cap_triggers_immediate_drain`, fixed.**
  - Before: a 100 ms timer window and a 50 ms bound, so a slow fsync
    alone could fail the test.
  - Now: the window is 10 s and the bound 5 s. Only the batch cap can
    drain inside that.
  - Mutant: a cap of 400 lets the timer drain at 10.03 s, and the test
    fails. Still killed.
- **`kiseki-raft` `durability_barrier_dominates_the_cost_of_an_append`,
  moved to the slow tier** (`#[ignore = "slow: …"]`). It measures an
  fsync-to-buffered ratio on the host, and failed #400's Tier 1 at 7.4x
  against its 10x bound. Tier 2 still runs it.
- **`kiseki-keymanager` `keyserver_binary` mTLS wait, widened** from 20 s
  to 60 s. `three_keyservers_share_one_raft_port_for_both_groups` timed
  out once under the full `make` load and passes alone in 0.9 s.
- Still open: kiseki-composition's
  `gateway_put_serializes_on_the_journal_mutex` (already in the slow
  tier, failed #402's Tier 2 once) and kiseki-log's
  `membership_add_refused_once_delta_log_pruned`.

**Merged (2026-12-19):** PR #410 (timing flakes). Every required check
passed.

### ControlService: requester from the certificate; flavors for tenants (2026-12-19)

Two of the D26a-ii follow-ups.
- **`request_access` requester.** It is now the admin identity
  (`CN=<cn>`) that the server read from the certificate, carried in a new
  `authz::AuthenticatedIdentity` request extension. Before, it was the
  client's `requester` field.
  - Without TLS there is no certificate, so the client's field is kept.
  - Test: `the_requester_is_the_certificate_identity`. Mutant, recording
    the client's field: the test fails. Killed.
- **`ListFlavors` and `MatchFlavor`** were cluster-admin-only. Now the
  cluster admin or any tenant may call them, as `api-contracts.md` lists
  Tenant Admin, and specs win. An SRE or an unknown caller is refused.
  Test: `the_flavor_catalog_is_readable_by_tenants`.
- **Removed:** `authz::ADMIN_ONLY_METHODS` and `is_admin_only`. No
  production code read them, and since #407 the list misdescribed the
  rules: it still marked `create_organization` as not admin-only.

**Merged (2026-12-19):** PR #411 (ControlService follow-ups). Every required
check passed.

### The scrub reads every shard (2026-12-19)

- **Found** (recorded at D28k as "the scrub reads shard 1 only").
  `runtime.rs` built the `ScrubScheduler` over `ShardId(1)` and the
  bootstrap tenant. Chunk rows live in the shard their delta routes to
  (`ChunkAndDelta`), and a tenant namespace has at least 3 shards with
  random ids (I-L10). So:
  - **Live:** the under-replication scrub never scanned a chunk outside
    shard 1. No such chunk was ever repaired.
  - **Latent:** the orphan scrub's oracle looked a chunk up in shard 1
    under the bootstrap tenant only, so every other chunk read as
    unreferenced. It deleted none, only because a second defect holds it
    back. `LogChunkOracle` is rebuilt every pass and measures age from
    its own creation, so no chunk ever reaches the 24 h orphan TTL. As a
    result, the orphan scrub deletes nothing in production and reclaims
    no real orphan either.
  - Fixing the age before the shard coverage would have deleted every
    tenant fragment on every node.
- **Fix:**
  - `ScrubScheduler::new` takes a `ShardSource` (this node's shard ids,
    `RaftShardStore::shard_ids`) in place of one shard and one tenant.
  - `run_once` reads every shard's rows. The orphan scrub checks a chunk
    against the live (non-tombstoned) rows of all shards, any tenant.
  - With no shard to read, it deletes nothing (fail closed).
  - `repair_one_chunk` searches every shard.
  - The repairer keeps the bootstrap tenant, which `PutFragment`
    ignores; it uses only the pool.
- **Tests:**
  - `a_chunk_recorded_in_another_shard_is_not_an_orphan`, TTL zero,
    which bypasses the age defect. It **failed before the fix** ("a live
    chunk recorded in shard 7 was deleted as an orphan") and passes
    after.
  - `no_shard_to_read_deletes_nothing`.
  - `a_chunk_in_another_shard_is_scanned_for_repair`.
  - The five scrub BDD scenarios pass (26 steps).
- **Owed:** a real orphan age. The fix is per-chunk first-seen-unreferenced
  tracking. It is safe only while every node hosts every shard (D28g
  stage 1). Under a future 3-of-N placement, a node would see only its
  own shards' rows, and other shards' chunks would look orphaned again.
  The scrub's live set would have to come from every shard's leader.

### `HasFragment(0)` is false for an EC writer's dataless record (2026-12-19)

- **Found at D28k** (*checked*, not fixed until now). The node that writes
  an EC chunk keeps a dataless dedup record (`register_ec_chunk`).
  `HasFragment(0)` and the scrub oracle's local probe answered fragment 0
  from "a live record exists", so both reported "present" for that
  record. The scrub and the evacuator's post-copy check could be told
  fragment 0 was there when it was not.
- **Fix:**
  - `ChunkOps` and `AsyncChunkOps` gain `holds_chunk_bytes`. The
    persistent store answers exactly: a live record with extents, or a
    genuinely empty chunk (`data_bytes == 0`, an empty file). The EC
    record has `data_bytes > 0`, since production pads the envelope to
    its pre-EC length, and no extents.
  - Other stores keep the old answer, "a live record exists". Production
    uses the persistent store.
  - One helper, `scrub_adapters::holds_fragment`, now serves both the
    `HasFragment` handler and the oracle's local probe: fragment `i` is
    listed, or `i == 0` and the chunk's bytes are held.
- **Test:** `has_fragment_zero_is_false_for_a_dataless_ec_record`, on the
  persistent store:
  - the dataless record reads absent;
  - after fragment 0 is put there, it reads present;
  - an empty chunk reads present.
  - Mutant, back to the live-record answer: the test fails ("a dataless
    EC record was reported as holding fragment 0"). Killed.

### Node-to-node `SubmitControlCommand` fails under TLS (found 2026-12-19)

- **Found while building D28e hold forwarding.** ADR-025's 2026-12-15
  amendment says this RPC, under TLS, "admits only fabric node
  certificates". Under TLS it admits none. Two defects:
  - `open_admin_channel` always dials `http://` to the peer's data port.
    `StorageAdminService` shares that port, which runs mTLS whenever TLS
    is configured.
  - `StorageAdminAuthz` sits in front of the service under TLS. It wants
    a certificate with an admin OU and refuses a fabric node certificate
    before `admit_fabric_caller` runs.
- **Consequence (*reasoned from the code*, not run):** on a TLS cluster,
  forwarding a split or merge control write from a non-leader fails.
  The same goes for `forward_split_to_source_leader`. The multi-node BDD
  clusters run plaintext, so nothing exercised this.
- Fixing it is the first step of hold forwarding.
- **Fixed (same day):**
  - `open_admin_channel` dials `https://` with the node's fabric client
    identity and the cluster CA (`peer_client_tls`) when TLS is
    configured; the SNI is the peer's host.
  - `authorize` admits a fabric node certificate for
    `SubmitControlCommand`, and nothing else for it. An admin OU is
    refused there, and a fabric certificate opens no other RPC.
  - Test `submit_control_command_admits_fabric_nodes_only`. Mutant: drop
    the branch and the test fails. Killed.
  - End to end, scenario "On an mTLS cluster a follower forwards
    retention holds to the control-plane leader"
    (`multi-node-raft.feature`): a cluster admin places and releases a
    hold through a follower over mTLS, and both are acknowledged. It
    passes (6 steps). Mutant: the forward dials plaintext, as before.
    The hold fails `Unavailable` and the scenario fails. Killed. Split
    and merge forwarding share the channel but have no mTLS scenario of
    their own.

### D28e: a follower forwards retention holds to the control-plane leader (2026-12-19)

- **Decision (taken here, from the earlier ADR):** forwarding uses
  ADR-025's internal `SubmitControlCommand` (2026-12-15 amendment). It
  does not add a new path. The request gains `wait_for_voters`. When it
  is set, the leader answers only after `submit_and_wait_for_voters`, so
  "acked ⇒ honoured" (ADR-051 rev 2) holds for a hold acked by a follower.
  Split and merge forwarding keep `wait_for_voters: false`.
- **Built:** `ControlRaftHoldRegistry::with_forwarding(peers, tls)`. On a
  follower the registry forwards to the leader instead of refusing. With
  no address for the leader it still refuses and names it. A forwarded
  command that fails or times out is reported as "not confirmed on every
  node", as on the leader.
- **Test:** the I-C2b scenario now places its hold through a follower. It
  passes (12 steps). Mutant: the follower refuses, as before. The
  scenario fails at the placing step (`Unavailable`). Killed.
- **Still owed:** TTL expiry (holds stay active until released, which
  ADR-051 rev 2 decision 4 permits).

### D28k: the evictor's chunk check has a test (2026-12-19)

- **Gap:** at D28k, the mutant that dropped the evictor's chunk check
  survived. The scenario's evacuation always finished before the voter
  removals, so nothing saw the order, and only `chunks_name`'s unit test
  held the clause.
- **Change:** the condition is now one pure function, `drain_complete`.
  A node may be evicted only if both hold:
  - no shard keeps it in its membership (`evictable`);
  - every shard's rows were read, and no live row places a slot on it.
  The evictor calls `drain_complete`. An unreadable shard still counts as
  naming the node, as before.
- **Test:** `eviction_waits_for_the_chunks_as_well_as_the_slots`. With
  no slot left, each of these still holds eviction: a live chunk slot on
  the node, or an unreadable shard. Mutant: the chunk clause ignored, and
  the test fails ("a live chunk slot on the node must hold its
  eviction"). Killed.
- This is unit level. A mutant at the call site, one that skips
  `drain_complete`, is still not seen by any scenario.
- **Checked, still owed (D28k-i): new placements skip draining nodes.**
  The read path recomputes a chunk's placement from `cluster_nodes`
  (`placement_for`). Only a relocation feeds the overrides index that
  reads consult (`RelocateChunkFragment` apply, and
  `attach_placement_overrides` at boot). So a write that skipped a
  draining node would be unreadable wherever the computed placement
  differs. A correct build needs four parts:
  1. the draining set as a live source on the write path;
  2. EC placement and replication peers computed without it;
  3. the gateway's row recording the placement actually used (today it
     records the static `cluster_placement`);
  4. a row flag that feeds the overrides index on apply, as `relocated`
     does.
  This is not built. Convergence does not depend on it: the evacuator
  moves new chunks too, and the drain timeout bounds the drain.

### Flake: `membership_add_refused_once_delta_log_pruned` follows the leader (2026-12-19)

- **Cause (from the 2026-12-18 failure, `ForwardToLeader`):** the test
  helper `advance_hydrator` found the leader once, then `.expect`ed its
  `AdvanceWatermark` write. Under load, leadership moved in between.
- **Fix:** the helper re-resolves the leader and retries on
  `ForwardToLeader` within 30 s. Other errors still panic. The write is
  idempotent (a watermark only advances), and the test's assertions are
  unchanged.
- **Checked:** both `membership_add_*` tests pass, 5 of 5 runs alone. The
  failure was never reproduced on demand, so this removes the race seen
  in the log; it is not shown to have caused every failure.
- The journal-mutex flake no longer affects Tier 1:
  `gateway_put_serializes_on_the_journal_mutex` is `#[ignore = "slow:
  …"]`.

### Flake: a keyserver that never listened (2026-12-19, diagnosis only)

- **Seen:** `keyserver_grpc_refuses_a_storage_node_certificate_its_crl_revokes`
  failed once under `make`: "keyserver did not accept an mTLS connection
  within 60s". It was the last test of the run, when load is lowest. It
  passed 3 of 3 alone, in under 1.3 s.
- **Not known:** why. The likely cause is the keyserver process dying, for
  example a `free_port` race, rather than slowness, because 60 s is
  roughly 50× its loaded start time. That is *not checked*, since the
  harness sent stderr to `/dev/null`.
- **Change:** `spawn` writes stderr to `<data>.stderr` and records the
  pid per port. The timeout message now says whether the keyserver is
  running or gone and includes its stderr. The suite passes (9 of 9). The
  next occurrence will name the cause; no fix is claimed.

### D26a-iii: `/admin/keys/shred` no longer records a shred that did not happen (2026-12-19)

- **Was:** `POST /admin/keys/shred` appended a `KeyDestruction`
  force-override event to the tenant's audit shard and destroyed no key.
  The audit log therefore recorded a crypto-shred that never happened.
  `kiseki-admin keys shred` called it after an "IRREVERSIBLE" prompt.
- **Change:**
  - The endpoint answers 501 and records nothing. Its message names
    where crypto-shred runs: the keyserver's `ShredTenantKeys`, or the
    break-glass `Propose`/`Approve`/`ExecuteTenantShred` RPCs.
  - `kiseki-admin keys shred` is still parsed, but refused without
    contacting a server.
  - `crypto_shred_force_override_event` now has no caller.
- **I-A2 needed another emitter** (noted at D26a). Its scenario now uses
  the record a cross-tenant read writes into the read tenant's shard
  (`record_cross_tenant_audit_read`): reading tenant A's export on
  node-1 must leave a record of that read in A's export and nothing of
  A's in B's.
  - The scenario passes (6 steps).
  - `verification/run-mutant.sh I-A2` reports **KILLED** (1 scenario, 1
    failed) with the new emitter. The lemma stays WIRED.
- **Docs:** `cli.md`, `key-management.md`, `cluster-management.md`,
  `grpc.md`, `rest.md` and `troubleshooting.md`; the I-A7 row of
  `enforcement-map.md`; a marked ist note under ADR-057's emitter
  inventory (both copies).
- **Still owed:** a keyserver client in `kiseki-admin` for the break-glass
  RPCs (mTLS), and the keyserver's audit sink (D29c).
- **Built (same day): `kiseki-admin keys break-glass`.**
  - Steps: `propose <tenant> --reason`, `approve <id>`,
    `respond <id> --acknowledge|--object` and `execute <id> [--yes]`.
  - Each calls the keyserver's D26a RPC over mTLS with the caller's own
    certificate: `--keyserver`, `--ca`, `--cert`, `--key`, or
    `KISEKI_KEYSERVER` / `KISEKI_ADMIN_*`.
  - `execute` asks for the request id to be retyped unless `--yes`.
  - The keyserver decides who may call each step.
  - `keys shred` now points to it.
- **Tests:**
  - `keys_break_glass_parses_each_step` (every step, plus five
    refusals).
  - Scenario "An operator runs a break-glass shred with kiseki-admin
    (D26a)" (`key-management.feature`). It drives the real binary
    against a real keyserver. One run is acknowledged; the other is a
    second-admin approval, then a force override after the window. It
    passes (17 steps). Mutant: the CLI inverts the tenant's answer, the
    execute is refused ("the tenant admin objected"), and the scenario
    fails. Killed.
- Still owed: the keyserver audit sink (D29c).

### Owner decisions, 2026-12-19 (D26c-i, D26a-ii, D26a-i)

- **D26c-i (mlock failure):** in dev and test a node that cannot mlock its
  key cache warns and runs; in production it **refuses to start**.
- **D26a-ii (tenant credentials):** a tenant-admin certificate and a
  tenant workload certificate **differ**. The admin acts for the tenant
  (break-glass response, `ShredTenantKeys`, control-plane tenant calls); a
  workload only accesses data. The credential shape is analyst work, below.
- **D26a-i (hold before shred):** the keyserver checks retention holds
  before any shred; "a logical feature for the keyserver".
- **Confirmed:** break-glass is the dual-admin override: a proposer, a
  second admin, and the objection window, unless the tenant acknowledges.
- **Follow-up answers (same day):**
  - **Profile switch:** a new setting `KISEKI_PROFILE=production|test|dev`.
    **Unset means production**, so a forgotten setting fails safe. Dev
    boxes and CI set `dev` or `test` explicitly. D26c-i reads it: an mlock
    failure stops the node under `production`.
  - **D26a-ii credential shape:** a tenant-admin certificate carries the
    canonical tenant SAN plus `OU=tenant-admin`, mirroring cluster admins'
    `OU=admin`. A certificate with the tenant SAN and no such OU is a
    workload, with data access only.
  - **D26a-i mechanism:** when a shred is about to run, the keyserver asks
    the control plane whether the tenant has a retention hold. It refuses
    if one exists or if no answer can be obtained (fail closed).
  - **D26a-iv:** under `production` a break-glass window below 24 h stops
    the keyserver from starting. `dev` and `test` may shorten it.
- **Still open:** D26a-v (an invariant for who may shred), D29c (the
  keyserver audit sink), and hold TTL expiry semantics.
- **Build order:** profile switch with D26c-i and D26a-iv, then D26a-ii,
  then D26a-i.
- **Clarification (owner, same day): the profile is per cluster, not per
  node.** No node may run a weaker profile than its cluster. Design, taken
  here:
  - The bootstrap node records the profile in the control-plane Raft
    state when the cluster is created. The keyserver group records its own
    in the key-group Raft at bootstrap.
  - Every node and keyserver compares its `KISEKI_PROFILE` (unset =
    production) with the recorded value, and refuses to start or join on
    a mismatch.
  - Boot-time rules (mlock, the shred window) read the node's own value.
    That value must equal the cluster's, so production rules hold on
    every node of a production cluster.
  - The first step built below (per-process checks) is a prerequisite.
    It does not meet the cluster rule on its own.
- **Built (2026-12-19), profile switch + D26c-i + D26a-iv:**
  - `kiseki_common::profile`: unset or blank means production; an
    unknown value refuses to start.
  - `key_memory_lock_verdict` and `kiseki_crypto::keys::key_memory_lockable`
    are called by both `kiseki-server` main and the keyserver's `run`.
  - The keyserver config refuses a shred window under 24 h when the
    profile is production.
  - Control plane: `ControlCommand::SetClusterProfile`, where the first
    record stands and is carried in snapshots.
    `cluster_control/profile_watch.rs` has the leader record its own
    profile, and any node whose profile differs exits with status 1.
  - The harnesses and test keyservers set `test`; the dev compose files
    set `dev`.
  - Tests:
    - `unset_is_production_and_typos_refuse`;
    - `only_production_refuses_unlocked_key_memory`;
    - `a_node_stops_unless_its_profile_is_the_clusters`;
    - `keyserver_refuses_a_short_shred_window_under_production` (binary);
    - scenario "A node whose deployment profile differs from its
      cluster's stops".
  - Mutants, both killed: the window check disabled; the watcher returns
    instead of exiting on a mismatch.
  - **Not covered by a test:** the production mlock refusal itself. This
    box and CI lock 32 bytes without trouble, so only the pure verdict
    is tested.
- **Owed, D26c-ii:**
  - The key group does not record a profile, so one keyserver could run
    `dev` in a production key group. It needs a key-group Raft record
    and a startup comparison, mirroring the control plane.
  - Whether a storage cluster may use a key group whose profile differs
    is not yet decided. Recommended: no; nodes compare at their first
    key fetch.
- **Built (2026-12-19), D26c-ii:**
  - The system key group records its first leader's profile
    (`KeyCommand::SetGroupProfile`, first record stands, carried in
    snapshots). `OpenRaftKeyStore::agree_group_profile` runs before the
    keyserver serves; a member whose own profile differs refuses to start.
  - The second half was decided here under the owner's "the profile is
    for the whole cluster": keyservers count as part of the cluster.
    `CurrentEpochResponse.profile` (proto field 3) reports the group's
    profile. A storage node whose profile differs exits at key
    acquisition (`master_key::keygroup_profile_verdict`). An empty report,
    from an older keyserver, is accepted.
  - Tests: `keyserver_refuses_to_serve_a_key_group_of_another_profile`
    (binary; it also asserts the reported profile) and
    `a_node_refuses_a_key_group_of_another_profile` (unit).
  - Mutants, both killed: a mismatch accepted; the profile not reported.
  - **Not covered end to end:** a storage node actually exiting against a
    key group of another profile. Only the verdict is tested, and the
    call site is one line.
- **Correction (2026-12-19), D26a-i condition, my error:**
  - The question I put to the owner said the keyserver "refuses if a
    hold exists". That is the reverse of ADR-010 §Mechanism 3 and I-C2b
    (Confirmed: "set hold → crypto-shred → hold expires → GC eligible").
  - Under those, an active hold lets the shred **proceed**; physical GC
    stays blocked. A shred is **blocked** when **no** hold exists and
    the tenant's compliance tags imply retention, unless an explicit
    override (`force_without_hold_check`) is given and audited.
  - The specs and the earlier ADR decide this, so it is not a rule-8
    conflict. The owner's decision stands as "the keyserver checks
    holds", with ADR-010's condition.
  - The owner's mechanism answer stands: ask the control plane when the
    shred is about to run, and fail closed if it gives no answer.
  - A break-glass execution is itself the dual-admin override, so whether
    it counts as `force_without_hold_check` is a question for D26a-i's
    design. Default taken: **no**. Break-glass overrides the tenant's
    consent, not the retention check. A hold-less, retention-tagged
    tenant needs an explicit override flag on the request, audited.
- **Built (2026-12-19), D26a-ii:**
  - `kiseki_transport::roles::OU_TENANT_ADMIN` (`tenant-admin`) and
    `tenant_admin_identity`: a tenant admin is `tenant_identity` plus an
    exact `OU=tenant-admin`. `tenant_identity` itself is unchanged and
    still names the tenant on the data path, for workloads too.
  - Keyserver: `ShredTenantKeys` and `RespondTenantShred` call
    `require_tenant_admin`. A workload certificate gets
    `PERMISSION_DENIED`.
  - `ControlService`: `control_role_for` maps only a tenant admin's
    certificate to `CallerRole::Tenant`. A workload's maps to `Unknown`.
  - ADR-025 gains a marked clarification: the tenant is named by the SAN,
    the role by the OU. The ADR already gave ControlService tenant ops to
    the tenant admin; only its "OU = tenant ID" encoding was out of line
    with I-NG21 and I-Auth3.
  - Fixtures: `mint_client`/`tenant_store_client`/`write_client_cert`
    take an OU. The tenant helpers mint `tenant-admin`, and new
    `workload` helpers mint none.
  - Tests:
    - `only_the_tenant_admin_ou_names_a_tenant_admin` (unit);
    - `control_role_for` maps a workload to `Unknown`;
    - the keyserver binary break-glass test refuses the workload's respond
      and shred;
    - the D26a scenario's caller list includes "the tenant's own
      workload". All 13 shred scenarios pass.
  - Mutant: `tenant_admin_identity` ignoring the OU. Killed by the binary
    test and the role-mapping unit test.
  - **Still owed (D26a-v):** an invariant line stating who may shred.
    `invariants.md` carries none yet. Adding one changes the 218 count
    and needs a §5 role, so it is analyst work for its own commit.
- **D26a-i blocked on a prerequisite (checked 2026-12-19):**
  - The verified kernel `can_shred_with_compliance` and its wrapper
    `kiseki_crypto::shred::check_shred_allowed` exist, but have no
    production caller. The 2026-12-15 shred-compliance escalation is
    still open on exactly that.
  - Wiring the keyserver to them now would enforce nothing, because the
    compliance tags have no replicated source:
    - every `NamespaceFidelity` that production builds has empty
      `compliance_tags` (`web/admin_extra.rs:591`);
    - org-level tags live in `kiseki-control`'s `TenantStore`, which is
      in memory on each node and lost on restart.
  - The kernel would only ever see "no retention tags", so a caller
    built today would be a wrapper, not enforcement.
  - **Prerequisite, owed (D26a-vi):** compliance tags in replicated
    control-plane state (ADR-010 Mechanism 1), and the automatic holds
    of Mechanism 2. D26a-i follows them.
- **Course check (2026-12-19):**
  - The lemma gate is unchanged by #418–#420: 9 ENFORCED, 13 WIRED,
    23 UNBUILT. They carried out owner decisions; they did not move
    lemmas.
  - None of their rules has an invariant: the per-cluster profile, the
    tenant-admin credential, the key-group profile. The code is ahead of
    the specs there, and the invariant lines are owed (D26a-v, plus a
    profile line) as one analyst commit.
  - Next: that analyst commit, then back to the UNBUILT lemmas.

### Plan loop restarted; D26 invariants and I-N6 (2026-12-19)

- **Method:** rule 8 in `.claude/CLAUDE.md` (the per-step loop) and a
  feedback memory now carry "continue unprompted, check the Lean side, use
  the roles". Per the owner, 2026-12-19.
- **Analyst:** I-O10, I-Auth6 and I-K22 were added as Π (now 221
  invariants, 69 obligations). `lemma-index` and `theorem-sync` pass, the
  safety rows are unchanged, and no Lean moved.
- **Adversary review of the rows (independent read):** nine findings.
  The rows were rewritten to say what the code does:
  - the break-glass condition is ack OR (approval AND the window since
    the proposal);
  - audit is via `kiseki_audit` tracing only, 𝒜 owed (D29c);
  - ADR-010's precondition is named;
  - I-Auth3 is cited, not the Proposed I-NG21;
  - the I-O10 cases are named, not a general rule.
  `theorem-gaps.md` G42a–c records the role questions: "sanctioned
  destroy" is undefined in (D), and I-Auth6 depends on D10's
  one-principal tenant.
- **Fixed from the review, D26c-iii:** `KISEKI_DEV_INSECURE_MASTER_KEY=1`
  ran under production. `master_key::dev_key_verdict` now refuses it, and
  `runtime.rs` calls it at boot. Unit test
  `production_refuses_the_development_key`. The wiring is not tested
  end to end.
- **Owed from the review:**
  - **D26a-vii:** a tenant cannot learn of a pending break-glass request.
    No list RPC and no notification exist, so the objection right is
    nominal.
  - **D26c-iv:** whichever node first leads records the cluster profile,
    so a dev node can win at bootstrap. A node also serves before its
    watcher sees the record, and an empty key-group report is accepted.
  - **D26a-viii:** `tenant_identity` rejects only `OU=admin`, so a tenant
    SAN plus `OU=sre-on-call` passes both as a workload and as an SRE.
  - Whether the break-glass window should run from the approval rather
    than the proposal: undecided, recorded under I-K22.
- **I-N6, UNBUILT → WIRED:**
  - The row's "drains are not executed, events never reach `AuditLog`"
    was stale. Both emitters append to `AuditLog`
    (`web/admin_extra.rs:3398,3431`, `drain_driver.rs:505`), only after
    the commit.
  - The drain-abort scenario is tagged `@lemma:I-N6`. Mutant
    `verification/mutants/I-N6.patch` was killed.
  - It is not ENFORCED: no Anneal unit or bridge exists for lifecycle
    recording.
- **Gate:** 9 ENFORCED, 14 WIRED, 22 UNBUILT (was 13 and 23), 22 with a
  tagged scenario.
- **Next (loop):** the remaining A-row audit lemmas: I-T4c (pool RPCs),
  I-D2 (device transitions), then I-NG7. Each is "UNBUILT against #336"
  and may be stale like I-N6. Re-check first.
- **I-T4c, UNBUILT → WIRED (2026-12-19):**
  - The row's finding was still true: the pool RPCs emitted nothing.
  - `audit_pool_modification` now records `CreatePool`,
    `SetPoolDurability`, `SetPoolThresholds` and `RebalancePool` with the
    caller's identity, after the change took effect.
  - Unit test `pool_modifications_are_audited_with_the_admin` records the
    applied change and not the refused one. Mutant `I-T4c.patch` is killed
    by that test.
  - **Partial:** records are system-scoped. Routing them to each affected
    tenant's shard needs a pool → tenant map that does not exist.
    **D30a, architect, owed:** derive the map from namespace placement
    (`size_band_pools`, tier policy, default chain), or wait for
    ADR-051's reverse index.
  - Gate: 9 ENFORCED, 15 WIRED, 21 UNBUILT.
- **Next (loop):** I-D2, the device transitions.
- **I-D2, UNBUILT → WIRED (2026-12-19):**
  - Production makes two device transitions: a device joining a pool
    (`AddDevice`) and its removal (`RemoveDevice`). Both are now recorded
    with the admin's identity, after the change took effect.
  - `EvacuateDevice` changes no state, so it records nothing.
  - Health-driven Degraded and Failed transitions have no producer.
    **D30b, owed:** when the device state machine is built, every
    transition records.
  - Pool and device records now share `append_admin_record`. The I-T4c
    patch was regenerated against it; both mutants are killed by their
    unit tests.
  - Gate: 9 ENFORCED, 16 WIRED, 20 UNBUILT.
- **Next (loop):** I-NG7, the data-plane audit (the native SAN interceptor
  uses `NullAuditSink`).
- **I-NG7, still UNBUILT, first slice (2026-12-19):**
  - `native_audit::AuditLogSink` replaces `NullAuditSink`: the gRPC SAN
    interceptor's refusals become `AuthFailure` records. Unit test
    `a_refused_native_connection_is_recorded`.
  - The wiring is not tested end to end. The native-gateway scenarios
    drive the interceptor in process.
  - **Found:** no protocol records an accepted data-plane operation, so
    `I_NG7 := DeferredRecorded E .dataPlane` is unmet everywhere, not
    only on the native path. The TCP-framed listener and the other
    boundary rejections record nothing either.
  - **D30c:** the data-plane audit design (emission layer, δ_A window,
    gap records, backpressure exception, hot-path cost). An architect
    pass was requested; its answer is recorded when it lands.
- **D30c, architect verdict (2026-12-19, read-only pass):**
  - **Emission point:** the `Ok` arms of `InMemoryGateway`'s `read`,
    `write_impl`, `complete_multipart`, `delete` and `delete_by_name`.
    That covers every accepted op exactly once, because a forwarded write
    is `Err(ForwardToLeader)` at its origin.
  - **Bypasses:** NFS `nfs_ops.rs:464-470` and the fully buffered branch
    of pNFS `op_read_ds` serve reads from write buffers without calling
    the gateway. `TheoremModel.lean:310` counts reads as `.dataPlane`, so
    these branches need their own emit.
  - **Record shape:** `AuditEvent` has no namespace or workflow_ref field,
    and `ReadRequest` carries no principal. Add an `OpContext` to the
    requests and a trailing `detail` field. The latter needs a new Raft
    command variant, because postcard is positional.
  - **Mechanics:** a bounded channel feeds one writer per node, which
    flushes at most every δ_A/2. Overload makes the sender await; it
    never drops a record. Each flush writes a checkpoint, and boot appends
    a gap record per served tenant. Backpressure tenants append
    synchronously. kiseki-audit has nothing to reuse here.
  - **Blocked on D29a (decided here, not a rule-8 conflict):** the
    `AuditLog` is in memory and never evicts. At the measured NFS GET rate
    it would grow by about 18 GB an hour. Data-plane emission waits for
    the durable sink. Emitting into the in-memory log would trade a
    missing record for an OOM.
  - **Analyst, owed (D30d):** I-NG7's text is wrong in two places. It
    says records are "identical in shape to the existing S3 / NFS / FUSE
    events", but none exist. It says emission "auto-fires through
    `GatewayOps`", but the buffered reads bypass the gateway. FUSE
    client-cache hits never reach the server, yet E_sec names FUSE. The
    D29b entry above still says "route (c)"; the amendment chose deferred
    route (a).
- **I-NG23, UNBUILT → WIRED (2026-12-19):**
  - Native lease grants and releases are recorded on the tenant's shard
    with the SAN principal, as the new `NativeLease` event type. `Held`
    answers, failed releases and renewals record nothing.
  - Unit test `lease_grant_and_release_are_audited` kills the mutant
    `I-NG23.patch`.
  - Namespace and inode go into the description, because I-NG7's record
    shape does not exist yet (D30c).
  - **Found and fixed:** the audit Raft state machine had its own copy of
    the event-type decoder. It lacked `SecurityDowngradeEnabled`, so a
    replicated record of that type came back as `AdminAction`. It now
    calls the store's one decoder. `every_event_type_survives_replication`
    matches exhaustively, so a new variant must be listed. A mutant that
    deletes a decoder arm fails that test.
- **Next (loop):** the A row's remainder is blocked. I-A3 is presentation
  policy with nothing to bind. I-A7 needs the D29a sink. I-NG7 is D30c,
  waiting on D29a. I-WA8 waits on I-WA3's caller identity. **D29a is the
  common blocker, so it is the next item:** an architect pass on the
  durable, GC-consuming audit sink.
- **D29a, architect verdict (2026-12-19, read-only pass):**
  - **Sink:** the audit Raft group, committed on a quorum. A per-node
    durable log does not count. 𝒜 "satisfies (D)" (`theorem.md` §4 (A)),
    and I-A1 requires "same durability guarantees as the Log".
  - **Why the existing store cannot be wired as it is:**
    - nothing in production constructs `OpenRaftAuditStore`;
    - it runs its own listener, not the ADR-041 multiplexed transport;
    - its state machine never persists a snapshot, so a restart after
      openraft's post-snapshot purge loses events;
    - followers have no write forwarding.
  - **First slice (D29a-i):**
    - persist snapshots, modelled on `kiseki-log`'s `persist_snapshot`;
    - register on the multiplexed registry, as the control store does;
    - forward follower writes;
    - put a `ReplicatedAudit` adapter behind the existing
      `Arc<dyn AuditOps>`.
    - Then move I-T4c and I-D2 to committed appends.
    - Falsifier: on a 3-node cluster, modify a pool via node 1, kill
      node 1, then read the record from node 2. It fails today.
  - **Owed design choices (no ADR settles them):**
    - D29a-ii: a fallible `append` and an async `append_committed`, with
      the queue size and overflow rule.
    - D29a-iii: follower forwarding versus retry.
    - D29a-iv: snapshot format and joiner transfer for an unbounded
      history.
    - D29a-v: recording before the effect, for immediate classes.
    - D29a-vi: the boot checkpoint and per-tenant gap set.
    - D29a-vii: follower-read consistency for `/api/audit`, and retiring
      the peer fan-out.
  - **Analyst conflicts (D29d):**
    - (a) ADR-009's retention expiry has no support in `theorem.md`,
      which says 𝒜 is append-only. ADR-009 is the wrong layer unless a
      retention clause is added.
    - (b) I-A4 gates GC on capture and I-A5 on export. Reconcile them.
    - (c) ADR-009 says per-tenant Raft groups; the code has one group.
      The code is wrong against the ADR; build to it or amend.
    - (d) The theorem says immediate classes are "owed at once", which
      is not atomic across two Raft groups. Does a record before the
      effect, followed by an outcome record, meet route (a)?
    - None of these is a rule-8 conflict: each has a precedence answer or
      is a spec gap.
- **D29a-i, step 1 — audit snapshots are persisted (2026-12-19):**
  - #372's snapshot-file helpers moved from a private copy in
    `kiseki-log` into `kiseki_raft::snapshot_file`. The log shards and
    the audit group now share one implementation, and the file layout is
    unchanged.
  - `AuditStateMachine::with_snapshot_path` persists every built or
    installed snapshot before returning. An empty machine (a restart)
    offers the persisted snapshot back. `OpenRaftAuditStore` sets the
    path whenever it has a data dir.
  - Tests:
    - `a_built_audit_snapshot_survives_a_restart` (state machine);
    - `events_behind_a_purged_snapshot_survive_a_restart` (a real
      single-node Raft: append, snapshot, purge, shut down, reopen,
      expect the events).
  - Mutant `D29a-i.patch` (path not set) is killed by the second test.
  - **Not yet:** nothing in production builds the audit group. Still to
    do in D29a-i: multiplexed registration, follower forwarding, the
    `ReplicatedAudit` adapter, the runtime swap, and the 3-node
    kill-and-read scenario. No lemma verdict moves at this step.
- **D29a-iii, decided by default (2026-12-19; no ADR settles it):**
  - A follower forwards an audit append to the leader through a new
    `Append` RPC on the fabric port.
  - Only callers with fabric-role certificates are accepted, the same
    gate as `ClusterChunkService`. Only the leader serves it.
  - Any caller of this RPC can write audit records, so the adversary
    reviews it before merge.
  - The alternative, a follower retrying its own `client_write`, never
    succeeds on a follower.
- **D29a-i, step 2a — the audit group joins the multiplexed listener
  (2026-12-19):**
  - `OpenRaftAuditStore::open(node, peers, data_dir, registry)` registers
    the group on the node's ADR-041 listener before initializing.
  - Only the lowest-id member initializes a fresh group, as the key groups
    do. Before this, every member called `initialize`, which is unsafe
    for a multi-member group. `new` keeps its signature for the
    single-node callers.
  - Test `an_audit_record_reaches_every_member_over_the_shared_listener`
    runs three real listeners: an append via the leader reaches all
    three members. Mutant `D29a-i-registry.patch` (no registration)
    makes the test fail.
  - The runtime does not build the group yet. It is built at the swap
    (step 2d), after follower forwarding (2c), so no follower append is
    refused in between.
  - The standalone `spawn_rpc_server` listener still exists with no
    production caller; it is retired at 2d.
- **Security fix, ahead of D29a-iii (2026-12-19):** the default fabric
  transport (TCP-framed) accepted any Cluster-CA certificate, tenant
  certificates included, and checked no role. It now requires the fabric
  role at the handshake. See
  `specs/escalations/2026-12-19-fabric-tcp-listener-accepts-tenant-certificates.md`
  for the test, the mutant, and the three items still open.
- **D29a-iii adversary review (2026-12-19), verdict "proceed with
  changes":** the forwarding RPC waits for these.
  - **Idempotency:** each event needs an origin key
    `(origin_node, origin_seq)`, deduplicated in the state machine. F5
    duplicates plus lost replies would otherwise break I-WA8's "one
    event per occurrence".
  - **The trust claim was false:** being a voter is not the same as
    holding a fabric cert. Gate ForwardAppend with `cluster_role_id`,
    and refuse a SAN that does not map to a current voter. That needs a
    SAN→node map, which does not exist yet.
  - **Clients:** dial with a client config that requires the fabric role
    on the server.
  - **Provenance:** the leader stamps `forwarded_by`.
  - **Event types:** a closed wire enum; unknown values get
    INVALID_ARGUMENT.
  - Before merge: a rate limit per SAN; production refuses multi-node
    without TLS; and D29a-ii (fallible append) lands first, so a failed
    forward is not silently dropped.
  - **Reordered:** D29a-ii and the origin key come before 2c.
  - **Second defect, same escalation:** on mTLS clusters the runtime
    built TCP-framed fabric peers in plaintext, so the default fabric was
    partitioned. Peers now use TLS that requires the fabric role on the
    server. Test and mutant are recorded there. Still owed: a call
    timeout in the TCP-framed client, and the TLS compose cluster, which
    was not run.
- **Fabric SAN check made exact (2026-12-19):** `verify_fabric_san`, used
  by the gRPC fabric interceptor and the storage-admin node checks, now
  delegates to `roles::cluster_role_id`, the Raft listener's rule. The
  prefix match accepted `spiffe://cluster/fabric/a/b`. Its test and
  mutant are recorded in the fabric escalation.
- **Flake fixed in `events_behind_a_purged_snapshot_survive_a_restart`
  (#425's test, 2026-12-19):**
  - Under a loaded `make`, the in-process reopen returned `Unavailable`.
    The first store's log was still releasing its files. It passed 5/5
    in isolation. The test now retries the reopen for up to 30 s.
  - `OpenRaftAuditStore::open` logs the underlying error instead of
    discarding it.
  - The D29a-i mutant still fails, through the reopen: with the log
    purged and no snapshot on disk, openraft cannot start. Its patch was
    regenerated.
- **Course check (2026-12-19, after #421–#428):**
  - Gate on main: 9 ENFORCED, 17 WIRED, 19 UNBUILT (I-T4c, I-D2, I-N6
    and I-NG23 to WIRED). Two security defects in the default fabric
    transport were found and fixed (#427), plus an exact SAN check
    (#428).
  - The A row is blocked behind D29a. D29a-ii's failure semantics depend
    on D29d(d), which records "owed at once" against a non-atomic commit
    across two groups. An analyst pass on D29d was requested so the
    building does not run ahead of the spec.
  - Back to the non-audit UNBUILT lemmas: **I-V1** next. The view stream
    processor is not a log consumer, and the leader's watermark
    supervisor gathers only the hydrator. An architect pass on the design
    was requested, because it touches the I-L4 GC boundary.
- **D29d analyst verdicts (2026-12-19):** none is a rule-8 stop, and no
  Lean statement changes.
  - **(a) ADR-009 is wrong.** `theorem.md:283`, I-A1 and `A_appendOnly`
    forbid expiry. Fix: a marked note in ADR-009 saying archival moves
    tiers and deletes nothing. Consequence: D29a-iv, snapshots of an
    unbounded history, is mandatory.
  - **(b) The wording of I-A5, I-L4 and `theorem.md:320` is wrong.** The
    formal content (`I_prune`: `b ≤ auditW`) ties GC to *capture*, not
    export. The reword of two Confirmed invariants is owed as **G43a**,
    owner approval needed. Until approved, code binds GC to capture,
    which is what the Lean says.
  - **(c) Per-tenant groups (ADR-009) vs one group (code):** the theorem
    is neutral. Owner decision owed as **D29d-c** (*decided 2026-12-20:
    one group with per-tenant logical streams, ADR-009 amended; see the
    2026-12-20 owner-decisions entry*): build per-tenant
    groups, or amend ADR-009 (one group, per-tenant shards and
    watermarks; per-tenant groups on a scale trigger). Building
    continues on one group, since either option refines 𝒜.
  - **(d) Record before the effect, then an outcome record, meets route
    (a).** Effect-then-record does not: a crash loses the record. A
    failed record append fails the operation. Every one of the 11
    production emitter functions is immediate class. No deferred
    emitter exists, so D29a-ii is an awaited, fallible
    `append_committed`; the queued path has no caller yet. Proposed
    `theorem.md` sentence after :300 is owed with G43a.
  - Corrections: there are 14 production `append` sites, not ~60. The
    rest are tests.
  - Not checked (adversary): AuthFailure write-ahead as a DoS lever on
    the audit group; Lean `I_A7` is stronger than the `theorem.md:350`
    table.
- **I-V1 architect verdict (2026-12-19): blocked on D27a, an owner
  decision.**
  - The shipped `ViewId(1)` loop runs with `NoopHandler`. It materialises
    nothing and serves no read. Registering it as a log consumer would
    let a view that serves nothing block GC.
  - Under D27a(a), the composition store plus hydrator is the view, and
    the hydrator is already a gathered consumer. I-V1 then needs only:
    - a creation rule: refuse a view once `gc_boundary > 1`, as
      `guard_replica_add` does;
    - a view gap check (ADR-040 §D6.3). `read_deltas` below the boundary
      silently returns later deltas, `openraft_store.rs:1054`;
    - the `kiseki-view` loop retired or registered.
  - If views must be consumers anyway, the design is a per-consumer
    supervisor plan: stall the consumer, not the round, using the
    unchanged verified `watermark_admits`. No kernel change is needed
    for WIRED. `RemoveConsumer` on discard is owed for (P).
  - The brief was wrong: ADR-014 is S3 scope, not views.
  - Owed: **D27a**, owner. I-V1 stays UNBUILT.
- **D29a-ii slice built (2026-12-19), per D29d(d):**
  - `AuditOps::append_committed` is a fallible, awaited append. The
    default for infallible stores appends and succeeds. The replicated
    adapter (2d) will override it to await the quorum commit.
  - `storage_admin`'s pool (I-T4c) and device (I-D2) actions now run
    through `audited`:
    1. `"<action>: requested"` is committed before the effect. A refused
       append fails the RPC with `UNAVAILABLE`, and the effect is not
       attempted.
    2. The effect runs.
    3. `"…: applied"` or `"…: refused: <reason>"` is appended. A failure
       here is logged, because the effect has already happened.
  - Refused attempts are now recorded too, which the old tests asserted
    against. Their expectations were updated.
  - Test `a_pool_change_the_audit_log_cannot_record_is_not_made` uses a
    store that refuses every commit. Mutant `D29a-ii.patch` (effect
    first, error ignored) fails it. `I-T4c.patch` and `I-D2.patch` were
    regenerated against the new helpers, and both still fail their
    tests.
  - Verdicts unchanged (WIRED). The shipped store is still the in-memory
    log, so nothing in production can refuse yet.
  - Remaining emitters to move, all immediate class: tuning, drain and
    eviction, lease, key rotation, admin audit queries, AuthFailure (DoS
    question open), security downgrade.
  - The ADR-009 note (D29d-a) landed in the same branch.
- **Flake, diagnosis only (2026-12-19):** under a loaded `make`,
  `kiseki-keymanager::keyserver_group member_that_lost_its_disk_is_restored`
  panicked inside openraft 0.10.0-alpha.21 (`engine_impl.rs:813`,
  `assertion failed: self.leader.is_none()`). It passed 3/3 in isolation
  and on a full `make` re-run. Not seen before in `specs/`. An openraft
  internal assertion is not a test-timing bug, so record a second
  occurrence before adding a retry.
- **D29a-ii, tuning (2026-12-19, stacked on #429):**
  - `SetTuningParams` validates first. It then commits one
    `"SetTuningParams <name>: <old> -> <new>: requested"` per planned
    change before `set`, and `"…: applied"` lines from the value `set`
    replaced. A concurrent change shows there.
  - A refused record fails the RPC with `UNAVAILABLE` and leaves the
    parameters unchanged. Test:
    `a_tuning_change_the_audit_log_cannot_record_is_not_made`. Mutant:
    `D29a-ii-tuning.patch` (refusal ignored), which fails it.
  - `I-A6.patch` had stopped applying. It was regenerated: all tuning
    records are suppressed, and `set_tuning_params_audits_each_changed_parameter`
    fails.
- **Stale mutant found by sweeping every `storage_admin.rs` patch:**
  `I-L15.patch` no longer applied on main; its context drifted. It was
  regenerated with the same mutation (skip the control-plane
  `RecordSplit` proposal), and it compiles. **Not re-run:** its killer is
  the multi-node BDD scenario, and Tier 2 will exercise it.
  The lemma gate checked only that a patch existed, not that it applied.
- **D31a built (2026-12-19):** `lemma-obligations.py` now runs `git apply
  --check` on each recorded `<lemma>.patch`. Negative test: main's stale
  `I-N3.patch` fails the gate with "no longer applies"; the regenerated
  one passes.
  - The full sweep found four stale patches: I-L15, I-A6, I-CS1, I-N3.
    All four were regenerated with the same mutation.
  - **Re-run:**
    - I-A6, killed by `set_tuning_params_audits_each_changed_parameter`;
    - I-CS1, killed by `minority_min_acks_still_needs_a_voter_majority`.
  - **Not re-run:** I-L15 and I-N3, whose killers are multi-node BDD
    scenarios. Their recorded `killed` dates predate the regeneration.
  - Gate result: 9 ENFORCED, 17 WIRED, 19 UNBUILT, unchanged.
- **Keyserver flake, second occurrence (2026-12-19), partly diagnosed:**
  - `node_client_fetches_the_current_key` timed out under `make`. The
    harness added last time reported "pid … is gone; stderr:" with
    nothing after it. The keyserver died; it was not slow.
  - **Why stderr was empty (checked):** `kiseki-keyserver` logs through
    `tracing_subscriber::fmt()`, which writes to **stdout**. The harness
    sent stdout to `/dev/null`, so the binary's own "refusing to start" /
    "stopped" error was discarded.
  - **Change:** stdout and stderr now go to one file. `diagnose` also
    reports the zombie's wait status (exit code or signal), from
    `/proc/<pid>/stat` field 52.
  - **Probe:** run with an invalid `KISEKI_PROFILE`, it reported "gone,
    exit code 1" plus the keyserver's error line. The change was
    reverted after the probe. The suite passes, 11/11.
  - **Cause still unknown:** the leading guess is a `free_port` race (the
    port is taken between `free_port` and the keyserver's bind). The next
    occurrence will show it.
- **D29a-ii, drain and cancel (2026-12-19):**
  - `POST /admin/drains` and `/admin/drains/cancel` commit
    `"node N: Active -> Draining: requested"` (or `"…drain cancelled
    (I-N7): requested"`) before submitting `SetNodeDraining`. They then
    append `"…: applied"` or `"…: refused: <err>"`.
  - A refused record returns 503, and nothing is submitted.
  - The BDD step matches by substring, so the I-N6 scenarios still
    match.
  - Test: `a_drain_the_audit_log_cannot_record_is_not_started`, against a
    real single-node control store over a five-node view. Its positive
    half shows the drain accepted with both records. Mutant:
    `D29a-ii-drain.patch` (refusal ignored), which fails it.
    `I-N6.patch` still applies.
  - **Not moved yet:** the evictor's
    `"Draining -> Evicted"` and the abort records in `drain_driver.rs`
    are emitted by a background task after the effect. Their route (a)
    form (record, then propose the eviction) is the next slice.
- **D29a-ii, evictor (2026-12-19):**
  - `spawn_evictor` runs each eviction or abort through
    `recorded_transition`:
    1. `"<transition>: requested"` is committed first. If the audit log
       refuses it, nothing is proposed and the next tick retries.
    2. The control-plane proposal runs.
    3. `"…: applied"` or `"…: refused: <err>"` is appended.
  - Before this, only committed transitions were recorded, and only
    after the effect. Failed proposals are now recorded as refused
    attempts. Under a persistent failure, the leader writes a pair every
    `DRAIN_TICK`; the audit noise is accepted for now.
  - Test: `a_lifecycle_transition_the_audit_log_cannot_record_is_not_proposed`,
    on the helper. Mutant: `D29a-ii-evict.patch` (refusal ignored), which
    fails it.
  - `I-N6.patch` no longer applied and was regenerated with the same
    meaning: the transition is proposed and recorded nowhere. **Not
    re-run:** its killer is the I-N6 BDD scenario.
  - **Left in D29a-ii:**
    - native lease grant and release;
    - key rotation;
    - admin audit-query access records;
    - AuthFailure (the adversary's DoS question is open);
    - the security-downgrade record.
- **D29a-ii, native leases (2026-12-19):**
  - `acquire_lease` and `release_lease` commit `"AcquireLease requested…"`
    or `"ReleaseLease requested: lease X"` before touching the lease
    table, and fail `UNAVAILABLE` if the log refuses.
  - They then record every outcome:
    - granted;
    - refused: held;
    - refused: node draining;
    - released;
    - refused: not found;
    - refused: not held by the caller.
    Before this, only grants and releases were recorded, after the fact.
  - The record volume per lease call is now 2, up from 0–1. The audit
    group's capacity for that is part of D29a-iv / D30c.
  - Test: `a_lease_the_audit_log_cannot_record_is_not_granted`. The inode
    stays free: a later unaudited acquire is granted. Mutant:
    `D29a-ii-lease.patch` (refusal ignored), which fails it.
  - `I-NG23.patch` was regenerated (record dropped) and re-run. It is
    killed by `lease_grant_and_release_are_audited`, whose expected trail
    is now 8 lines.
- **Adversary review of AuthFailure and the D29a-ii slices
  (2026-12-19):**
  - **The SAN-interceptor AuthFailure is not immediate class; D29d's
    verdict on it is withdrawn.**
    - The closed E_sec table (`theorem.md:337-350`) has no
      authentication-failure row. The refusal happens before any tenant
      is known, so it is no `Event` in the model.
    - The connection is already refused, so there is no effect to
      withhold.
    - The sink is synchronous inside a synchronous tonic interceptor, so
      it cannot await `append_committed`.
    - Only a valid Cluster-CA certificate without a tenant SAN reaches
      it. A certificate-less attacker fails the handshake first.
    - Owed **D13b** (analyst): list SAN-interceptor refusals under
      "Outside E_sec". Implement them as a rate-limited metric plus
      sampled, best-effort records.
  - **HIGH-MEDIUM, fixed here:** a tenant-A certificate sending a
    tenant-B payload was refused by `enforce_san_payload_tenant_match`
    with **no record**. That is the tenant-bearing `.policy` event the
    `bridge_I_A7_policy` bridge models, so cross-tenant probes were
    invisible.
    - All 15 call sites now go through `ServerImpl::enforce_tenant`,
      which commits an `AuthFailure` naming the certificate's SAN on the
      system shard. A failed append is logged, and the request is refused
      either way.
    - Test: `a_cross_tenant_request_is_recorded`. Mutant:
      `I-NG7-cross-tenant.patch` (no record), which fails it.
    - Owed **D31b**: the probed tenant's own trail.
    - I-NG7 stays UNBUILT (D30c).
  - **Open findings:**
    - **MEDIUM:** an authenticated tenant can force two awaited records
      per lease call, refusals included, with no rate limit. Once the
      store is replicated, that is a cross-tenant latency lever on the
      one shared group (D29d-c, decided 2026-12-20; D29a-iv).
    - **LOW-MEDIUM:** `api_drain_cancel` does not check that `node_id`
      exists, and the body's `admin` claim has no length limit.
    - **LOW:** `drain_capacity_refusal` uses fire-and-forget `append`.
    - **LOW:** the evictor writes a requested/refused pair every tick
      while its proposal fails.
    - **LOW:** `peer_principal` is always `None` in the interceptor's
      AuthFailure.
    - **CHECKED:** the TCP-framed listener's SAN refusal audits nothing,
      so the two bindings disagree on I-NG7.
    - **Nit:** an orphan I-A6 doc line sits above
      `audit_pool_modification`.
  - **Confirmed sound:** no refusal path in `audited`, `record_before`,
    `recorded_transition` or `audit_lease` performs the effect, and no
    tenant data reaches the system shard.
  - `D29a-ii-lease.patch` was regenerated after this edit shifted its
    context, and re-run (killed).
- **Adversary LOW findings fixed (2026-12-19, stacked on #434):**
  - **Unknown node:** `api_drain_cancel` now refuses a node the cluster
    does not have with 404, before recording or proposing anything, as
    `api_drain` does. Test:
    `cancelling_a_drain_on_an_unknown_node_is_refused`. Mutant:
    `drain-cancel-unknown-node.patch`.
  - **Claim length:** `http_admin_actor` caps the claimed operator name at
    64 characters before it reaches any lifecycle record. Test:
    `a_claimed_operator_name_is_capped`. Mutant:
    `claimed-operator-cap.patch`.
  - **Nit:** the orphan I-A6 doc line above `audit_pool_modification`
    was removed.
  - **Still open:**
    - `drain_capacity_refusal`'s fire-and-forget append. It is a
      refusal with no effect, so the change would be consistency only;
    - evictor noise under a persistent proposal failure;
    - lease record volume;
    - the TCP-framed SAN refusal audits nothing;
    - `peer_principal` is `None` in the interceptor.
- **D29a-ii, cross-tenant audit reads (2026-12-19):**
  - `record_cross_tenant_audit_read` already ran before the query. It
    now commits through `append_committed`.
  - If the log refuses the record, `/admin/audit/query` returns 503 with
    no events, and the dashboard fragment shows a refusal. The tenant's
    trail cannot miss a read it was promised (I-A3 opt-in).
  - Test: `a_cross_tenant_audit_read_the_log_cannot_record_is_refused`.
    Its positive half finds the record in the tenant's shard. Mutant:
    `D29a-ii-audit-read.patch` (refusal ignored), which fails it.
- **Key rotation is not moved, deliberately.** `MemKeyStore::rotate`'s
  `KeyRotation` record has no production caller: `set_audit_log` is
  called only by the acceptance world and a unit test. The production
  keyserver writes no 𝒜 record at all (D29c, owed). Converting it would
  prove nothing; D29c owns it.
- **D29a-ii status:** pool, device, tuning, drain, cancel, evictor,
  lease and cross-tenant read are moved. Remaining:
  - the security-downgrade record (`metrics.rs`, `runtime.rs`);
  - AuthFailure, reclassified as outside E_sec (D13b).
- **D29a-ii, the I-A3 downgrade (2026-12-19):**
  - `emit_cross_tenant_audit_posture` commits the
    `SecurityDowngradeEnabled` record at boot. The downgrade takes effect
    only once that record is committed.
  - If the log refuses it, `audit_cross_tenant_read` is switched off for
    the process, an error is logged, and cross-tenant reads stay refused.
  - Test: `the_audit_downgrade_applies_only_once_recorded`. Mutant:
    `D29a-ii-downgrade.patch` (the flag is left on), which fails it.
  - **D29a-ii is now complete for every production emitter in E_sec.**
    AuthFailure goes by D13b; key rotation by D29c.
  - **Nit owed:** `RefusingAudit` is now duplicated in five test modules.
    A shared test double in `kiseki-audit` behind a `testing` feature
    would remove the copies.
  - **Next in D29a:** the origin idempotency key `(origin_node,
    origin_seq)`, then 2c (forwarding, with the adversary's changes),
    then 2d (`ReplicatedAudit` overriding `append_committed` with the
    quorum commit, which is where every slice above starts to bite).
- **D29a origin idempotency key built (2026-12-19):**
  - `AuditCommand::AppendEventFrom { origin_node, origin_seq, … }`. It
    is the third variant, postcard discriminant 2, so persisted logs of
    the first two still decode.
  - The audit state machine applies one `(origin_node, origin_seq)` once,
    and answers `Ok` instead of `Appended` for a repeat. The window is
    kept per origin and travels in the snapshot (`#[serde(default)]`, so
    old snapshots parse).
  - **D31c, decided by default:** the window holds the last 4096
    `origin_seq`s per origin. A retry older than that many later records
    from the same node would apply twice. A forwarder retries within
    seconds.
  - The single-node `RaftAuditStore` ignores the key: it has no
    forwarding.
  - **Tests:**
    - `a_record_proposed_twice_is_applied_once`;
    - `an_installed_snapshot_keeps_the_idempotency_window`, through the
      real build/install path;
    - `the_origin_window_is_bounded_and_old_snapshots_parse`;
    - `the_origin_variant_is_discriminant_two`.
  - **Mutants:**
    - `D29a-origin-dedupe.patch`: a repeat applied again;
    - `D29a-origin-snapshot.patch`: install forgets the window. Its first
      test **survived** it, because that test rebuilt state by hand
      instead of installing. The install-path test was added and kills
      it.
  - Nothing emits `AppendEventFrom` yet. Forwarding (2c) is its first
    writer.
- **Shared audit test double (2026-12-19):** `kiseki-audit` gains a
  `testing` feature exporting `testing::RefusingAudit`. The five
  hand-copied refusing stores in `storage_admin`, `admin_extra`,
  `drain_driver`, `metrics` and the native server now use it.
  - The first, block-matching removal also deleted the test that
    followed each copy in three files. That was caught by comparing
    per-file `#[test]` counts against HEAD; the files were restored and
    redone. All five counts now equal HEAD's, and every mutant patch
    still applies.
- **D29a step 2c, architect design (2026-12-19), recorded before building:**
  - **Transport: an authenticated aux RPC on the ADR-041 Raft listener,
    not the gRPC data port.** This amends D29a-iii's "fabric port".
    - The listener and its client both require the fabric role at the
      handshake (`runtime.rs:262,269`).
    - The gRPC data port admits tenant certificates. `peer_client_tls`
      does not require the server's fabric role.
    - `ShardDispatch` passes no peer identity. 2c-1 adds
      `register_aux_authenticated`, fed from the leaf certificate
      extracted once per connection.
  - **Wire:**
    - A closed `WireEventType` with exhaustive mappings; an unknown value
      is refused, never decoded as `AdminAction`.
    - No `origin_node` on the wire: the leader sets it from the
      authenticated SAN. That is the `forwarded_by` stamp.
  - **SAN → voter:** exactly one `spiffe://cluster/fabric/node-<u64>`,
    and the u64 must be a current voter. Needs a
    `unique_cluster_role_id`.
  - **Retry:**
    - The follower retries with the same origin key until 15 s, then
      `Unavailable`.
    - The leader also writes `AppendEventFrom`, with itself as origin.
  - **Defect designed out before it ships:** `origin_seq` must be unique
    across restarts, or a restarted node's new records would be dropped
    as duplicates. Use a persisted boot epoch (high 24 bits) plus a
    counter (low 40 bits).
  - Production refuses a multi-node audit group without TLS
    (`audit_group_verdict`, modelled on `dev_key_verdict`).
  - **Slices:**
    - 2c-1: authenticated aux dispatch plus `unique_cluster_role_id`.
    - 2c-2: handler, client, binding, rate limit, epoch, and a 3-node
      mTLS test.
    - 2c-3: the profile verdict and per-node e2e PKI, then the adversary
      review.
  - **Owed owner decisions, before 2c-2 merges:**
    - **D32a:** `node-<raft_id>` as the fabric SAN issuance rule. The e2e
      rig shares one certificate carrying `kiseki-node1..3`, which
      defeats any binding.
    - **D32b:** the rate-limit default. 1000/s with a burst of 2000 is
      suggested, not measured.
    - **D32c:** whether `origin_node` must appear in query results.
      `AuditEvent` has no field for it.
  - 2c-1 depends on none of these, so it proceeds.
- **D29a step 2c-1 built (2026-12-19): the Raft listener tells an aux
  handler who called.**
  - `RaftRpcListener` captures the TLS peer's leaf certificate once per
    connection at the handshake (`PeerCert`).
  - `RegistryHandle::register_aux_authenticated` registers an
    `AuthenticatedDispatch`, called as `(Option<&[u8]> cert, tag,
    payload)`. It runs on the multiplexed (V3) path, the one
    `rpc_call_aux` uses, after the plain `aux` dispatcher declines a tag.
    The V2 fallthrough does not serve it.
  - A plaintext listener passes `None`, which the 2c-2 handler will
    refuse.
  - `roles::unique_cluster_role_id` returns a role id only when the
    certificate carries exactly one URI for that role.
    `cluster_role_id` takes the first match.
  - **Tests:**
    - `an_authenticated_aux_handler_sees_the_callers_certificate`, over
      a real mTLS listener: the client leaf arrives byte for byte, and a
      plaintext caller arrives as `None`;
    - `the_plain_aux_dispatcher_is_consulted_first`;
    - `a_certificate_naming_two_fabric_ids_has_no_unique_one`.
  - **Mutants:**
    - `D29a-2c1-peer-cert.patch`: the identity is dropped;
    - `D29a-2c1-unique-role.patch`: first match is accepted.
    Both fail their tests.
  - Nothing registers an authenticated dispatcher yet. The audit forward
    handler (2c-2) is its first caller, and waits on D32a–c.
- **D29a restart-safe `origin_seq` built (2026-12-19), the defect the 2c
  architect pass designed out:** `kiseki_audit::origin::OriginSequence`.
  - Each open takes a fresh boot epoch from
    `<data_dir>/audit-origin-epoch` and persists it before returning:
    written, synced, renamed into place, directory synced.
  - Values are `epoch << 40 | counter`. Every value from a later boot
    exceeds every value from an earlier one, so the state machine's
    window, which evicts its smallest entries first, also forgets earlier
    boots first.
  - A missing file is a fresh node, starting at epoch 1. A corrupt file
    refuses to open; it is never reset.
  - An exhausted boot (2^40 values) returns `None`; it never wraps into
    the next epoch's range.
  - **Tests:**
    - `a_restarted_node_never_reissues_an_origin_seq`;
    - `a_corrupt_epoch_file_is_refused_not_reset`;
    - `an_exhausted_boot_hands_out_nothing`.
  - **Mutants:**
    - `D29a-origin-epoch-persist.patch`: the epoch is not persisted;
    - `D29a-origin-epoch-reset.patch`: a corrupt file reads as fresh.
    Both fail their tests.
  - No production caller yet. The 2c-2 forwarding client and the leader's
    own `AppendEventFrom` path are its callers.
- **Adversary review of 2c-1 (#440), 2026-12-19: verdict "merge with
  follow-ups", no blocker.** M1 and M2 must land before 2c-2 relies on
  this code.
  - **M1:** the client aux pool was keyed by `(addr, tls.is_some())`.
    Two client identities dialling one address in one process would
    share a connection, so a single-process 3-node test would credit
    every forward to the first node. Fixed in the follow-up: the key
    carries the config's identity.
  - **M2:** the tests could not catch two plausible wrong
    implementations:
    - `chain.last()` instead of `chain.first()`, because the client sent
      only its leaf;
    - a peer kept per listener instead of per connection.
    The follow-up presents `[leaf, ca]`, runs two identities on one
    listener, and pins that a V2 frame never reaches an authenticated
    handler.
  - **L1:** `unique_cluster_role_id` read only the first SAN extension.
    webpki already rejects a repeated SAN at the handshake; the
    follow-up uses the unique-extension accessor anyway.
  - **L2, carried to 2c-2:**
    - `SpiffeId::parse` drops empty segments.
    - `u64::from_str` accepts `node-+2` and `node-02`, so the handler
      must format the parsed id back and require it to equal the SAN
      text.
  - **Confirmed fine:**
    - Production always hands the handler a certificate the handshake
      verified: client auth is mandatory and the fabric role is
      required.
    - The peer is captured per connection.
    - V2 cannot reach an authenticated handler.
    - Plain-aux-first ordering cannot be exploited.
    - No new DoS surface.
- **2c-1 review follow-ups built (2026-12-19): M1, M2 and L1 closed.**
  - **M1:** `AUX_MUX_POOLS` is keyed by `(addr, config pointer)`, with 0
    for plaintext. The pool holds its own `Arc` of the config, so the
    pointer cannot be reused while the pool lives.
  - **M2:**
    - The fixture's clients present `[leaf, ca]`.
    - New test `two_callers_on_one_listener_keep_their_own_identities`:
      two identities, three rounds, one listener, one process.
    - New test `a_v2_frame_never_reaches_an_authenticated_handler`.
  - **L1:** `unique_cluster_role_id` reads the SAN through
    `subject_alternative_name()`, the accessor that refuses a duplicate
    extension. Test: `a_second_san_extension_is_refused`.
  - **Mutants:**
    - `D29a-2c1-chain-end.patch`: `chain.last()`;
    - `D29a-2c1-pool-identity.patch`: M1 reverted;
    - `D29a-2c1-san-unique.patch`: the first extension only.
    Each fails its test.
  - **Not mutated:** a peer kept per listener. It has no one-line form.
    The two-identity test covers it, but no mutant shows that.
  - **L2 stays with 2c-2:** the handler formats the parsed node id back
    and requires it to equal the SAN text.
- **D26a-viii fixed (2026-12-19): a tenant SAN under an administrative
  OU names no tenant.**
  - `tenant_identity` refused only `OU=admin`. A tenant SAN beside
    `OU=sre-on-call` therefore passed both as that tenant's workload and
    as an SRE.
  - It now refuses all three role OUs. It checks each OU directly
    rather than calling `admin_role`, which returns `None` for two role
    OUs and would have let such a certificate through as a tenant.
  - No fixture relied on the old behaviour: the acceptance role
    certificates carry no tenant SAN.
  - Test: `a_tenant_san_under_an_admin_ou_names_no_tenant`. It failed
    before the fix. Mutant `D26a-viii-tenant-not-sre.patch` (only the
    admin OU) fails it.
  - `tenant_admin_identity` builds on `tenant_identity`, so the
    tenant-admin path inherits the refusal.
- **TCP-framed fabric client bounded (2026-12-19), the fabric
  escalation's owed call timeout.** A peer that accepted TCP and then
  went silent could hang a caller in three places:
  - the TLS handshake. It sat outside the connect bound and held the
    connection mutex, so every call queued behind it;
  - the request writes;
  - the response wait, whose pending entry was never removed.
  - **Fix:**
    - The 10 s connect bound now covers the handshake.
    - Writes and the response wait run under a 10 s call deadline,
      matching the gRPC fabric peer.
    - A write timeout invalidates the connection.
    - A response timeout removes the pending entry and returns
      `Unavailable`.
  - Tests and mutants are recorded in the escalation. All three mutants
    fail their tests.
  - The cluster layer's own outer deadlines (`lib.rs:427, 554, 900,
    1031`) are unchanged.
- **Phase 18g B6 built (2026-12-19): the native server enforces I-NG11's
  per-tenant stream cap.** Decided in Phase 18g, never built until now.
  - `ServerImpl::admit_stream(principal)` calls the verified
    `stream_open_admitted` and increments under one lock, so two opens
    cannot both take the last slot. It refuses with
    `ResourceExhausted{native_concurrent_stream_cap}`.
  - An RAII `StreamGuard` releases the slot however the stream ends.
  - `PutObjectStream` and `PutPart`, the two live streaming writes, call
    it before allocating a staging buffer. `WriteStream` is
    unimplemented.
  - The key is the caller's SAN tenant segment, because the payload
    tenant arrives only with the header.
  - A cap of 0 admits nothing, as the frozen spec requires.
  - **Tests:**
    - `the_server_caps_a_tenants_in_flight_streams` (unit);
    - `tests/native_stream_cap.rs`, a real tonic server:
      - `both_streaming_writes_are_refused_at_a_cap_of_zero`;
      - `a_held_stream_takes_the_last_slot_until_it_ends`.
  - **Mutants:**
    - `I-NG11-put-part-admit.patch`: `PutPart` is not admitted;
    - `I-NG11-slot-release.patch`: the slot is never released;
    - `I-NG11-cap-zero.patch`: 0 means unlimited.
    Each fails a test.
  - `stream_open_admitted` leaves `kernel-coverage-allow.txt`. Kernel
    coverage is 128/152, 24 allowlisted.
  - **Still owed from 18g:**
    - Flip the client's `cap == 0` reading
      (`kiseki-client/src/native/stream_slot.rs:52`). This is a
      breaking change, as 18g recorded.
    - `KISEKI_NATIVE_STREAM_CAP` is not read for the cap. The runtime
      reuses the name for a 64 MiB message size, a naming conflict to
      settle before wiring it.
    - A per-tenant cap from the control plane.
    - `kiseki_native_stream_cap_rejected_total`.
    - An I-NG7 security-failure record for a refusal. AuthFailure-class
      volume goes by D13b.
- **Phase 18g's client flip built (2026-12-19): the client's stream cap
  reads 0 as the server does.**
  - `StreamCapMap::try_acquire` now calls the verified
    `stream_open_admitted`, the server's rule. A cap of 0 admits nothing
    on either side.
  - This is a **breaking change**, as 18g recorded, for anyone who
    passed `with_stream_cap(0)` meaning unlimited. Nothing in the
    workspace does; every caller passes 256 or 8.
  - Test: `cap_zero_means_unlimited` is replaced by
    `cap_zero_admits_nothing`, which failed before the flip. Mutant
    `I-NG11-client-cap-zero.patch` restores the old guard and fails it.
  - The module doc no longer claims `KISEKI_NATIVE_STREAM_CAP` sets the
    cap.
  - The I-NG11 status row now reads WIRED.
  - Still owed: env wiring after the naming conflict is settled, a
    per-tenant cap from the control plane, a rejection metric, and the
    I-NG7 refusal record.
- **Phase 18g N8 built (2026-12-19): lease admission on a draining node
  follows I-NG14.**
  - `LeaseStore::acquire` refused every acquire while draining. I-NG14
    admits a lease whose TTL ends inside the quiesce window. Production
    was the layer in the wrong; the kernel matches the spec.
  - It now calls the verified `lease_acquire_on_node_allowed`.
  - The old test `drain_rejects_new_acquires` asserted the off-spec
    behaviour: a 30 s lease inside a 59.5 s window. It is replaced by
    `drain_admits_only_a_lease_that_ends_inside_the_window`, which
    failed before the fix. Mutant `I-NG14-drain-ttl.patch` (refuse
    all) fails it.
  - **Limit, stated so it is not read as enforcement:** no production
    code calls `begin_drain`. The node-drain flow does not reach the
    lease store, so the draining input is true only in tests. The
    status table reads PARTIAL.
  - The `kernel-coverage` depth-1 count now includes the kernel:
    129/152, 23 allowlisted. That is a reference, not a trigger.
  - Owed: ADR-042 §16.1 phase 6. Connect node drain to `begin_drain`,
    then un-defer the two `@drain` scenarios.
- **Two stale verified-status rows corrected (2026-12-19).** I-D2 and
  I-A6 still read UNBUILT ("emits nothing"). Re-checked against the
  code, both are WIRED since #429 and #430, with tests named in the
  rows. The test-quality findings in the old I-A6 row (a self-asserting
  `kiseki-control` test, three unbound BDD steps) still stand.
- **Keyserver test timeouts root-caused (2026-12-20): a port race in
  the harness.**
  - The intermittent 60 s timeouts in `keyserver_binary.rs`, earlier
    `node_client_fetches_the_current_key` and this time
    `break_glass_shred_needs_the_tenant_or_a_second_admin_and_the_window`,
    were diagnosed through the harness's own report (#430):
    `kiseki-keyserver: stopped error=keyserver gRPC: bind
    127.0.0.1:41051: Address already in use`, exit code 1.
  - `free_port()` released a `bind(0)` port. Under a loaded Tier 1 run,
    another connection's source port took it in the ~1.2 s before the
    keyserver bound it.
  - **Fix:** `free_port()` picks below the kernel's ephemeral range
    (20000–32000; this host and Linux default to 32768–60999), so the
    kernel never hands the port out. The walk is seeded per process and
    skips bound ports.
  - **No test or mutant:** it is a race with no deterministic falsifier.
    The evidence is the logged bind error. The suite passes 11/11 alone.
  - The acceptance fixture's `free_port`
    (`kiseki-acceptance/tests/steps/keyserver_fixture.rs:59`) has the
    same shape and is not changed. It is owed if it shows the same
    symptom.
- **ADR-042 §16.1 phase 6 built (2026-12-20): a node's drain reaches its
  native lease store.**
  - `ShardStoreApplyHook::attach_lease_drain` is attached in
    `runtime.rs` beside the native server.
    - When this node's `SetNodeDraining` applies, or the bulk draining
      set names it, the store enters drain mode. A cancel takes it out.
    - At attach, the hook reads the already-replicated state, so a drain
      applied before the native server existed is not missed.
  - `LeaseStore::begin_drain` is now idempotent. A new `end_drain`
    serves the cancel.
    - *Corrected 2026-12-20:* this entry first justified idempotence
      by saying "the control plane re-announces the draining set on
      every apply". That is false: `on_draining_nodes` fires only on
      snapshot install (`state_machine.rs:917`).
    - The real reason is that the same drain can arrive more than once:
      a repeated `SetNodeDraining`, a snapshot install, the sync at
      attach.
  - **Tests:**
    - `this_nodes_drain_reaches_its_lease_store`: through
      `dispatch_hook`, it covers another node's drain, this node's
      drain, a cancel, and the boot order;
    - `a_repeated_drain_keeps_its_first_deadline`.
  - **Mutants:**
    - `I-NG14-drain-reaches-leases.patch`;
    - `I-NG14-attach-sync.patch`;
    - `I-NG14-drain-idempotent.patch`.
    Each fails its test.
  - The I-NG14 row reads **WIRED, divergent scope**. Recorded, not
    decided:
    - I-NG14 gates leases on inodes whose shard leader is the draining
      node. The per-node store gates leases taken at that node.
    - After the window the store admits leases again, where the kernel
      would refuse.
    Settling either is an architect question (owed as D33a). The
    `@drain` scenarios stay deferred.
- **ADR-038 / I-PN6 drain half built (2026-12-20): a draining node's DS
  is left out of new pNFS layouts.**
  - **The gap:** the drain recall (D28l) removed cached layouts naming
    the draining DS. But `layout_get` put every configured DS into every
    new layout, so the next LAYOUTGET named the draining node again and
    undid the recall.
  - **The fix:**
    - `MdsLayoutManager` keeps a draining-DS set, which `layout_get`
      filters through the verified `node_eligible_for_new_layout`.
    - `recall_for_node` marks the DS under the recall's own lock.
    - The apply hook's cancel branch calls the new
      `PnfsDrainRecall::on_undrain`, which readmits it.
  - **Edge checked:** if every DS drains, the layout is empty. The NFS
    server already answers that with zero segments, and the client reads
    through the MDS (`nfs4_server.rs`, `stripes.first()` else-branch).
  - **Tests:**
    - `a_draining_ds_is_left_out_of_new_layouts` (new; it did not
      compile before the change);
    - `a_drain_recalls_the_layouts_naming_the_node`, extended with the
      readmit.
  - **Mutants:**
    - `I-PN6-drained-ds-excluded.patch`;
    - `I-PN6-recall-marks-draining.patch`;
    - `I-PN6-undrain-readmits.patch`.
    Each fails a test.
  - Kernel coverage is now 130/152, with 22 allowlisted.
  - **Layers:** I-PN6 is Proposed. ADR-038 (Accepted) states the same
    drain exclusion, so the two agree and nothing waits on D30c-style
    status. The `active_node_set` and shard-map halves are not built.
  - **Owed:** a drain that arrives by snapshot install
    (`on_draining_nodes`) neither recalls nor excludes. That predates
    this change: the recall had the same gap.
- **Two Phase 18h orphans re-classified as blocked (2026-12-20). The
  reasons are in the allowlist, not decided here.**
  - **N13, `staging_within_bounds`:** all three staging entry points call
    `record_staged(path, &[], 0)`. Staging walks nothing, so a bounds
    gate would gate constants.
  - **`should_refuse_skew_writes`:** `ClockSkewDetector` has no
    production constructor, so a write-path call would refuse nothing.
    I-T6 states flagging, not refusal. See the 2026-12-13 I-T6
    escalation.
  - The Phase 18h lines for both stand as written. These notes record
    why neither was taken.
- **I-PN6 snapshot and boot gaps closed (2026-12-20).**
  - The new `PnfsDrainRecall::sync` takes the whole draining set. Every
    known node in it is recalled and excluded; every other node is
    readmitted.
  - It runs in two places:
    - from `on_draining_nodes`, the snapshot-install path, which before
      neither recalled nor excluded;
    - from `attach_pnfs_recall`, against the already-replicated set, as
      the lease store does. A drain applied before the layout manager
      existed was missed before.
  - **Test:** `a_drain_by_snapshot_or_before_attach_reaches_new_layouts`
    covers both paths. It failed on the snapshot path first, as part of
    the recall test; it was split out because that test passed clippy's
    100-line limit.
  - **Mutants:** `I-PN6-snapshot-sync.patch` and
    `I-PN6-attach-sync.patch`, both killed.
  - **Also corrected:** the false "re-announces on every apply" claim,
    in the lease-store doc, its test comment, the I-NG14 map row and
    the phase 6 record. The doc edit made `I-NG14-drain-idempotent.patch`
    stale; it is regenerated and still killed.
- **Phase 18g stream-cap metric built (2026-12-20).**
  - `kiseki_native_stream_cap_rejected_total` is registered in
    `metrics.rs`. `ServerImpl::admit_stream` increments it on each
    refusal, through `with_stream_cap_rejected_counter`, which
    `runtime.rs` wires.
  - It has no tenant label. A per-tenant series would put tenant ids in
    cluster metrics, which is a policy question no ADR settles here.
  - **Test:** `a_refused_stream_is_counted`. It did not compile before
    the change, then showed two refusals counted and one admission not.
  - **Mutant:** `I-NG11-cap-rejected-counted.patch`, killed.
  - **Not tested:** the runtime wiring itself. A server-level metrics
    test would need a live native listener.
  - `docs/admin/monitoring.md` lists the metric under Populated.
  - Still owed from 18g:
    - the `KISEKI_NATIVE_STREAM_CAP` naming conflict;
    - a per-tenant cap;
    - the I-NG7 refusal record.
- **Phase 18g N9 built (2026-12-20): the `workflow_ref` write policy
  (I-NG19, ADR-042 §12).**
  - `ServerImpl::put_object`, which streaming writes reach too, calls the
    verified `workflow_ref_write_policy_outcome`. It runs after the
    tenant check and before any storage work.
    - **Required tenant, no `workflow_ref`:** refused with
      `InvalidArgument{workflow_ref_required}`, plus an `AuthFailure`
      record. A failed append is logged and the write is refused either
      way.
    - **Default policy:** the write proceeds and is counted in
      `kiseki_native_writes_unattributed_total{tenant}`. That label is
      the one the ADR names.
  - **Tests:**
    - `a_required_workflow_ref_refuses_an_unattributed_write`: refused,
      recorded, not stored, while a tagged write passes;
    - `an_unattributed_write_is_counted_by_default`.
    Neither compiled before the change.
  - **Mutants:**
    - `I-NG19-required-refuses.patch`;
    - `I-NG19-refusal-audited.patch`;
    - `I-NG19-unattributed-counted.patch`.
    All three are killed.
  - Kernel coverage is now 131/152, with 21 allowlisted.
  - **Honest limits:**
    - **D34a, architect, owed:** where `workflow_ref_required_for_writes`
      lives. ADR-042 says "per-tenant policy field" and the tenant store
      has none. Until it exists, production's required set is empty and
      every tenant runs the default. The refusal branch is reachable
      only through `with_workflow_ref_required`.
    - ADR-042's "substitute `unattributed` on the audit event" has no
      event to land on: native write audit events carry no
      `workflow_ref`.
    - *Corrected the same day by the adversary review:* this entry
      first said "`put_part` carries no `workflow_ref` and is not gated".
      That was false. See the review record below.
  - **Layers:** I-NG19 is Proposed, and ADR-042 §12 (Accepted) states
    the same rule, so the two agree.
- **Adversary review of the I-NG19 change (2026-12-20). The verdict was
  BLOCK; every finding is handled in the same PR.**
  - **F1, High, fixed.** Multipart bypassed the policy.
    - `InitMultipartRequest`, `PutPartHeader` and
      `CompleteMultipartRequest` all carry `ControlFields.workflow_ref`
      (`gateway_data.proto:492-524`). The reviewer stored an object
      through init → part → complete as a required tenant, with no
      refusal.
    - `init_multipart` is now gated, refusing before any part is
      buffered. `complete_multipart`, the call that creates the object,
      is gated on its own `workflow_ref`.
    - Test `a_required_workflow_ref_gates_multipart`; mutants
      `I-NG19-multipart-init-gated` and `-multipart-complete-gated`.
    - My first init mutant survived because it kept the `?`. The
      recorded one drops the result and is killed.
  - **F2, Medium, fixed.** The counter counted attempts, including
    failed writes. It now counts after the write succeeds. Mutant
    `I-NG19-count-after-write`.
  - **F3, Medium, fixed.** A proxied write was counted at both the
    origin and the leader. A request with `forwarded_from_node` set is
    not counted again. Mutant `I-NG19-forwarded-not-recounted`. Test
    `only_accepted_origin_writes_are_counted_unattributed` covers both
    F2 and F3.
  - **F4, Medium, recorded, not fixed.** Under an empty or dev SAN a
    caller picks the tenant, so it can mint `{tenant}` series. After F2
    only accepted writes count, which needs a registered namespace. The
    remaining exposure is the dev posture the SAN fallback already
    allows. The label itself is the ADR's.
  - **F5, Low, recorded.** `put_object_stream` buffers the whole body
    before the policy refuses. That is "before any storage work", but
    not before memory.
  - **F6, Low, fixed.** An unknown kernel outcome now fails closed
    (`Status::internal`).
  - **F7, Low, fixed.** The test now asserts the refusal record's actor
    (the SAN). Mutant `I-NG19-refusal-actor`. `AuthFailure` stays:
    there is no `SecurityFailure` variant.
  - **Pre-existing, found while fixing F1, not changed here.**
    `put_part_buffered` never calls `enforce_tenant`. Its doc promises
    `PermissionDenied` on a SAN mismatch, so a caller holding any
    `upload_id` can add parts under another tenant's upload. This is an
    I-NG1 / I-T1 gap and an escalation candidate.
  - **Reviewer's "not checked" items, still open:**
    - `delete_object` under ADR-042 §12's "writes";
    - namespace-to-tenant ownership in `ops.write`;
    - CI does not re-run `verification/mutants/`, so they are evidence
      at commit time only.
- **Native multipart `upload_id` signed and tenant-bound (2026-12-20;
  ADR-042 §11.1, gate-1 N4, I-NG1).** The section was first cited as
  §12, which is Audit. This is the pre-existing gap the
  I-NG19 fix uncovered.
  - **The gap:** native multipart handed out the gateway's raw UUID.
    `put_part_buffered` did not check the certificate at all. So anyone
    holding an id could add parts to, complete, or abort another
    tenant's upload.
  - The HMAC envelope ADR-042 specifies already existed in
    `native/multipart_upload_id.rs`, and its key in `SigningKeys`, with
    no caller.
  - **The fix:**
    - `init_multipart` signs the id (base64url, no padding), binding the
      tenant, the namespace and the gateway's UUID as `internal_handle`.
    - Part, completion and abort verify it against the SAN-checked
      tenant. A forged, unsigned or other-tenant id is
      `PermissionDenied`.
    - `put_part_buffered` now runs `enforce_tenant`.
  - **Test:** `an_upload_id_is_bound_to_its_tenant` covers:
    - another tenant's part, completion and abort;
    - a cross-tenant certificate claim;
    - a raw gateway id;
    - the owner's round trip.
  - **Mutants:**
    - `ADR042-upload-id-signed.patch`;
    - `ADR042-part-tenant-checked.patch`;
    - `ADR042-upload-id-tenant-bound.patch`;
    - `ADR042-complete-verified.patch`.
    All four are killed. The two I-NG19 multipart patches went stale
    after the edit and were regenerated; both are still killed.
  - **Behaviour change:** abort of an unsigned id is now refused. (This
    first said "where before it succeeded idempotently". Abort was never
    idempotent: a second abort fails `Internal`.) The only callers are the gRPC and
    TCP-framed adapters, which pass the id through, and the native
    client treats it as opaque.
  - **Limits:**
    - Under an empty or dev SAN the tenant is caller-chosen, so the
      binding holds only under mTLS.
    - The envelope is signed, not encrypted.
    - *Corrected by the review:* this first said "an id outlives a key
      epoch only within `SigningKeys`' grace". That is false:
      `prune_expired` has no production caller, so grace is never
      enforced and old-epoch ids verify until restart.
- **Adversary review of the signed `upload_id` (2026-12-20). The
  verdict was merge with follow-ups.**
  - **F1, High, escalated, not fixed here.** The S3 multipart verbs
    reach the same upload state with the raw id, and the plaintext
    envelope reveals it. The binding holds on the native handlers only,
    and the map row now says so.
  - **F2, Medium, escalated.** Key-epoch grace is never enforced
    (`prune_expired` has no production caller). The false limit
    sentence is corrected.
  - **F3, Medium, escalated.** Init does not check namespace ownership.
  - **F4, Low, fixed.** A refused id is recorded (`AuthFailure`, I-NG7).
    Mutant `ADR042-upload-id-refusal-audited`.
  - **F5, Low, fixed.** The false abort-idempotency doc is corrected.
  - **F6, Low, fixed.** The section references are fixed: §11.1, not
    §12. The HKDF salt mismatch against the ADR is escalated.
  - **F7, Low, fixed.** There is one opaque refusal message, and the
    reason goes to the log.
  - The four ADR042 / I-NG19 patches that went stale from the
    signature change were regenerated, and all are killed.
  - **Escalation:**
    `specs/escalations/2026-12-20-multipart-upload-ownership-is-not-enforced-across-surfaces.md`,
    with **D35 (architect) owed**: where upload ownership is enforced,
    whether the envelope is encrypted, and who prunes epochs.
- **ADR-042 §11.1 key-epoch grace enforced (2026-12-20). This is the
  signed-`upload_id` review's F2.**
  - `SigningKeys` kept retired epochs in `retired_at`, but nothing
    outside tests called `prune_expired`. So multipart upload ids minted
    under any past epoch verified until restart. ADR-042 says tokens
    "fail after grace".
    - *Corrected by the review:* this first named handle tokens and DEK
      fetch tickets too. Neither is minted in production: the
      handle-token functions have no production caller, and `fetch_dek`
      answers `keymanager_not_wired_in_phase_2`. Upload ids are the only
      live consumer.
  - **The fix:**
    - Every per-epoch lookup goes through `live()`, which refuses a
      retired epoch once `deadline <= clock()`.
    - The clock is the wall clock in production and injectable for
      tests (`with_clock`).
    - `rotate` drops expired epochs under its write lock, so retired
      keys do not accumulate.
  - **Test:** `an_epoch_past_its_grace_is_refused_without_a_prune`.
    All three key kinds are valid at deadline −1 and refused at the
    deadline; the current epoch is unaffected. It did not compile
    before the change.
  - **Mutants:** `ADR042-grace-enforced.patch` (grace never ends) and
    `ADR042-grace-boundary.patch` (`<` for `<=`), both killed.
  - Two existing tests rotated at synthetic `now=1_000` and relied on
    the missing check. They now inject a clock reading 1_000.
  - **Not done:**
    - ADR-042's `Unauthenticated{token_epoch_stale}` after grace. The
      handle-token path returns its own error, and upload ids return the
      opaque `PermissionDenied`.
    - No test pins the prune in `rotate`. It is memory hygiene, not
      correctness.
  - The D35 escalation is updated: item 3 is fixed, and the "who prunes"
    question is settled by the ADR.
- **Adversary review of the key-epoch grace change (2026-12-20). The
  verdict was BLOCK on F1, and it is fixed in the same PR.**
  - **F1, Medium, a regression the change introduced, fixed.**
    - Rotating 1→2 and then back 2→1 inside grace left epoch 1 current
      with its stale deadline. Once that passed, the *current* epoch
      was refused and every upload-id mint failed.
    - `rotate` now clears the new epoch's deadline, and `live()` never
      refuses the current epoch.
    - The node does follow a backward keyserver epoch:
      `MasterKeyRing::promote` accepts any held epoch.
    - Test `a_back_rotation_keeps_the_current_epoch_valid`. Mutant
      `ADR042-back-rotation-current` removes both defenses; either one
      alone is redundant, and a mutant removing one survives, which is
      recorded rather than hidden.
  - **F2, Medium, owed as D35b (analyst).** An upload spanning a
    rotation by more than grace cannot be completed or aborted natively.
    The refusal's audit record now says "key epoch past rotation grace",
    not "not issued to this tenant", so it no longer reads as a forgery.
  - **F3, Low, recorded.** Wall-clock jumps move the grace window.
    `Instant`-based deadlines would not, but `rotate` takes wall millis
    from its caller.
  - **F4, Low, fixed.** Under zero grace, a rotation between reading
    the epoch and signing refused the mint. `sign_upload_id` retries
    once with the new current epoch. No test pins it: it is a race.
  - **F5, Low, recorded.**
    - The default wall clock is not pinned by any test. A mutant making
      it return 0 would survive.
    - `live()` is not a verified kernel, so this is WIRED-level
      evidence.
  - **F6, Low, fixed.** The record named handle tokens and DEK tickets
    as live consumers; they are not. The escalation's "settled by the
    ADR" wording is corrected.
  - Four ADR042 patches that went stale from the edit were regenerated,
    and all are killed.
- **I-T1: a write into another tenant's namespace is refused
  (2026-12-20).** Found while tracing D35's namespace-ownership item.
  - **The gap:** `InMemoryGateway::write_impl` took the tenant from the
    namespace, not the request, and never compared the two.
    - Shown by a test: tenant B, with a certificate matching its own
      payload tenant, wrote into tenant A's namespace through native
      `put_object`. The object was stored under A.
    - Every single-object write reaches `write_impl` (S3, NFS, the pNFS
      DS flush, native). Multipart does not. On S3 the case is moot today,
      because S3 serves every request as the bootstrap tenant (the
      2026-12-15 escalation, row 1).
  - **The fix:** a write whose tenant differs from the namespace owner
    is refused as `NamespaceNotFound` before any crypto or storage work,
    with the same message as a namespace that does not exist.
  - **Test:** `a_tenant_cannot_write_into_another_tenants_namespace`,
    which failed before the fix with the object stored. **Mutants:**
    `I-T1-namespace-owner-write` and `I-T1-refusal-indistinguishable`,
    killed by that unit test. `run-mutant.sh` cannot run them, because
    no scenario is tagged `@lemma:I-T1`.
  - The compare is inline, like the read path. The verified
    `is_same_tenant_u128` sits in `kiseki-control`, which the gateway
    does not depend on.
  - **Lemma verdict unchanged.** I-T1's bridge hypothesis concerns cache
    admission. The evidence row records the write-side fix as a note.
  - **Not covered:** multipart init, because `start_multipart` takes no
    tenant (D35).
  - **Adversary review: BLOCK, both findings fixed in the same PR.**
    - **F1, High:** three `@library` BDD scenarios in
      `protocol-gateway.feature` went red.
      - Their steps registered `default` under `org-pharma` in the
        standalone `comp_store` only, then wrote through the gateway,
        whose `default` is owned by `org-test`
        (`tests/world/legacy.rs:119`).
      - **The harness relied on the cross-tenant write.** The 18
        gateway-writing steps in `gateway.rs` and `protocol.rs` now use
        `ensure_namespace_in_gateway`, which registers the namespace
        under the writer.
    - **F2, Medium:** the first refusal's message differed from a
      missing namespace's. It is now identical; pinned by the test and
      mutant `I-T1-refusal-indistinguishable`.
      - **Still leaking, recorded:**
        - timing: the missing-namespace path fails only at `create`,
          after its chunk writes, which also leaves orphan chunks;
        - composition level: cross-tenant get and delete answer
          PermissionDenied, not NotFound;
        - S3 CreateBucket answers 200 for a bucket another tenant owns.
    - **F3–F6, Low, no change needed:**
      - an unknown namespace is refused by every `create` path;
      - forwarded writes are re-checked on the leader;
      - nothing with side effects runs before the check;
      - no production writer crosses tenants. One behaviour change: S3
        or NFS writes into an admin-created namespace of a non-bootstrap
        tenant now answer NotFound.
    - **F7, recorded:**
      - the S3 SigV4 path and the non-proxy native branch are not
        exercised;
      - no test pins that nothing is chunk-written on refusal.
    - **F8:** the records were corrected (existence, surfaces, how the
      mutant was killed).
  - **Full BDD (Tier 2) on the branch: 399 of 408 passed in the first
    run, which overlapped a reviewer's scratch build.**
    - On a quiet re-run, 7 of the 9 failures passed. They were cluster
      startups that timed out under load.
    - **Main's Tier 2 has been red since `b2a3a6bb` (2026-12-19).** The
      I-A6 tuning scenario (`authentication.feature:74`) expected one
      audit record with an exact description. That commit made the
      change record `: requested` before acting and `: applied` after,
      so the step could never match.
      - Runs 50569504061, 50572882764 and 50577901344 each failed on
        that step, one of them also on the throughput flake. The last
        green run is at `a4c05e32`.
      - The step now requires both records, in order, by the admin.
      - The scenario passes locally.
    - The drained-voter scenario (`multi-node-raft.feature:699`)
      failed once under load and passed twice when run alone.
- **I-NG7: a stream refused at the I-NG11 cap is recorded
  (2026-12-20).** I-NG7 names the stream cap among the proto-boundary
  refusals that must emit a security-failure record. `admit_stream`
  only bumped a counter.
  - `ServerImpl::admit_stream_audited` wraps it. A refusal appends an
    `AuthFailure` record naming the SAN principal. The record is
    system-scoped (`tenant_id: None`), because the stream is refused
    before its header names a tenant. A failed append is logged, and the
    stream is refused either way.
  - Both streaming handlers (`PutObjectStream`, `PutPart`) call it.
  - **Tests:**
    - `a_refused_stream_is_recorded` (unit): an admitted stream leaves
      no record; a refused one leaves one, with the actor and no tenant.
    - `both_streaming_writes_are_refused_at_a_cap_of_zero` (the wire
      test): it now requires one record per refused stream through a
      real tonic server.
  - **Mutants:** `I-NG7-stream-cap-refusal-recorded`,
    `I-NG7-put-object-stream-audited` and `I-NG7-put-part-audited`, all
    killed. `I-NG11-put-part-admit` went stale on the changed line and
    was regenerated; it is killed.
  - **Owed, D36 (architect): refusal records grow the audit log without
    bound.**
    - The native server writes to the in-memory `AuditLog`
      (`runtime.rs:1454`). `append_committed` is a synchronous push onto
      a per-shard `Vec` that nothing trims (`kiseki-audit/src/store.rs:182`).
    - Each refusal retains roughly 300 bytes until restart. That holds
      for every recorded refusal (cross-tenant, workflow_ref,
      upload_id), not only the stream cap. This change adds a trigger,
      not the vector.
    - *Corrected by the review:* the first wording called each refusal a
      consensus-backed write. It is not; the store has no consensus and
      no I/O.
    - The design question: retention, sampling or rate-limiting of
      refusal records, and how that squares with I-NG7's "no native op
      escapes the audit pipeline". It sits next to the in-memory log
      itself, row 4 of `specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`,
      now amended.
  - The I-NG7 evidence row was stale: it said the I-NG1 payload
    mismatch records nothing, but `enforce_tenant` records it.
    Corrected. I-NG12 and I-NG14 were not checked. The verdict stays
    UNBUILT, because accepted data-plane operations are unrecorded.
  - **Adversary review: merge with follow-ups.**
    - F1, Medium: the amplification note named the wrong cost. Corrected
      above, and the escalation row amended.
    - F2, Low, recorded: the wire test runs without the SAN interceptor,
      so it pins only the record count. The actor, the absent tenant and
      "no record on admission" are pinned by the unit test on the bare
      server only.
    - F3, Low, recorded: the cap is keyed on the SAN tenant, so the
      refused tenant is known. Leaving it out keeps the record out of
      that tenant's I-A2 export, the same debt as `enforce_tenant`'s
      D31b. `AuditEvent` has no `namespace_id` or `workflow_ref` field
      for any record.
    - F4, cosmetic: a mutant patch's line numbers were stale; it was
      regenerated.
    - No defect found in lock ordering, slot accounting or coverage.
      `admit_stream` has no other caller, and the TCP-framed listener
      has no streaming verbs.
  - **The remaining two refusals I-NG7 names, checked 2026-12-20:**
    - **I-NG14 (lease on a draining node):** recorded, but as a
      tenant-scoped `NativeLease` outcome, not a security-failure event.
      Whether a drain refusal is a security failure at all is part of
      D30c's design.
    - **I-NG12 (fenced write):** cannot occur on any shipped surface.
      - The fencing token is carried only on the handle-based
        `Write`/`WriteStream` RPCs, and those answer `unimplemented`, as
        does `Open` (`grpc/adapter.rs:331`, `:357`, `:364`).
      - `LeaseStore::check_fencing_token` has no production caller. That
        has been on record since Phase 22c; the reason was not.
      - So `AcquireLease` grants leases whose fencing tokens nothing
        consumes: a lease fences nothing today. The I-NG12 rejection is
        unbuilt until the POSIX handle path exists.
- **Phase 19b done (2026-12-20): I-PN1's DS handle check is the verified
  kernel.** This follows the 2026-12-11 decision (escalation N12; plan
  §19b), not a new one.
  - *A first attempt overrode it, and was reverted before commit.* It
    wired the four-conjunct `pnfs_fh_valid_on_ds` alone, which refused
    legacy per-stripe handles. Re-reading §19b showed the decision was
    to keep accepting them under their own predicate.
  - **Kernel:** `pnfs_fh_valid_on_ds_legacy_stripe` (unrevoked, MAC,
    unexpired) is appended at EOF of `pnfs_security_kernel.rs`.
    - It is proven as unit 22's `body_7`, with a `FhValidLegacyContract`,
      a `SatisfiesIPN1FhValidLegacy` predicate and three non-vacuity
      witnesses.
    - The existing `pnfs_fh_valid_on_ds` keeps its name, per §19b.
    - The unit verified standalone (`anneal verify --request`): 0 sorry,
      axioms `[propext]`.
  - **DS:**
    - `fh_shape` classifies a handle once. PUTFH applies exactly one
      predicate. READ and WRITE use the same classifier for their offset
      math, so admissibility and offset translation cannot disagree.
    - Before, PUTFH re-implemented three conjuncts inline and never
      consulted `stripe_index`.
  - **Found:** no test checked that the DS refuses a recalled handle.
    A mutant ignoring the recall list survived the whole gateway crate.
    `putfh_refuses_a_recalled_fh4` now pins it.
  - **Tests:** `putfh_refuses_a_recalled_fh4` and
    `putfh_judges_a_legacy_per_stripe_fh4_by_its_own_rule` (live legacy
    accepted; expired or forged legacy refused). **Mutants:** six, all
    killed.
  - **Figures:**
    - kernel coverage 131/152 → 133/153 (both pNFS handle predicates
      gained a caller; the admissible set is unchanged, see the review
      below);
    - proven production functions 160 → 161 (the README table sum);
    - unit 22's row 7 → 8 fns.
  - I-PN1 refines I-T1; it is not a safety lemma, so the lemma gate does
    not move. The I-PN1 map row reads WIRED; no tagged scenario drives a
    DS over the wire.
  - **Adversary review of #457: merge with follow-ups. It found no
    correctness or security defect; the DS admits exactly the handles it
    admitted before.**
    - **F1, Medium, fixed:** legacy READ and WRITE offset translation was
      unpinned. A mutant forcing whole-segment math survived in each.
      - The READ test now asserts the offset the gateway saw.
      - A new WRITE test reads the buffer back at the absolute offset.
      - Mutants `I-PN1-legacy-read-offset` and `-legacy-write-offset`,
        killed.
    - **F2, Medium, fixed:** legacy revocation was unpinned.
      - `putfh_refuses_a_recalled_legacy_fh4` covers it. It recalls the
        handle through a `#[cfg(test)]` hook, because production recalls
        go through cached layouts, which hold only whole-segment
        handles. In production a legacy handle is never recalled.
      - Mutant `I-PN1-legacy-revocation`, killed.
    - **F3, Low, records corrected:** the whole-segment predicate's
      `stripe_index` conjunct cannot fail at its only caller, so the
      admissible set is unchanged. N12 is closed by the decided split,
      not by a behaviour change. A mutant dropping that conjunct
      survives every test; only Lean catches it.
    - **F4, Low, fixed although it predates this change:** the legacy
      stripe base used a plain multiply. With `overflow-checks` on and
      `KISEKI_PNFS_STRIPE_BYTES` unbounded, it could panic. It is now
      `saturating_mul`. It was never reachable by an attacker: it needs
      a valid MAC.
    - **F5, Low, fixed:** the README row now names both predicates.
    - F6 and F7, information only: the Lean contract matches the Rust,
      and body 7 is the new function. The witnesses show the predicate
      is consistent, not that the contract is non-vacuous; all eight
      bodies share that pattern.

- **Phase 19a, done 2026-12-20 (branch `parity/inode-successor-kernel`).**
  Lemma: none directly. I-NG22 refines I-V2 (ρ), so the lemma gate does not
  move. Unit 23 (`inplace_native_gateway_kernel`).
  - **Kernel and proof:** `inode_successor_exists` (`last < u64::MAX`) is
    appended at EOF as body 10.
    - `SatisfiesING22SuccessorExists` and `SuccExistsContract` are its spec.
    - `successor_guard_excludes_wrap` proves that a guard-admitted step
      returns `last + 1`.
    - Five witnesses were added: next-inode at `u64Max`, the guard at 100,
      `u64Max - 1` and `u64Max`, and stream cap at `cap = 0` (19e (b)).
    - The single unit verified at the first attempt: 15/15 crate bodies,
      0 sorry, `[propext]`.
  - **Production:** the three FUSE allocators now go through
    `KisekiFuse::allocate_ino`. It refuses with ENOSPC when the guard is
    false and mutates nothing; otherwise it steps with
    `next_monotonic_inode`.
    - Before this, the bare `+= 1` **panicked** at `u64::MAX`, because the
      release profile keeps `overflow-checks`. The 2026-12-11 escalation
      said it wraps in release; that was wrong, and N11 is corrected.
  - **A premise the plan missed:** `fuse_fs` always compiles, but
    kiseki-proto was an optional dependency enabled only by `native`.
    - `cargo tree` showed kiseki-proto was already compiled into every
      client build (through kiseki-gateway, kiseki-advisory,
      kiseki-chunk-cluster and kiseki-control). It is now an unconditional
      dependency and was dropped from `native`'s list. This adds nothing
      to the build.
    - `arch-check` constrains only kiseki-control. `cargo check` passes for
      `--no-default-features`, `native`, `fuse` and `--all-features`.
  - **Evidence:** the failing test came first: it panicked with "attempt to
    add with overflow" at `mkdir_in`.
    - Test `an_exhausted_inode_counter_refuses_with_enospc`.
    - Five mutants, all killed: `I-NG22-successor-guard`,
      `-successor-boundary`, `-create-site-guarded`, `-mkdir-site-guarded`
      and `-symlink-site-guarded`.
  - **Figures:** kernel coverage 133/153 → 135/154 (19 orphaned,
    19 allowlisted); proven production functions 161 → 162. The figure is
    computed from the README rows: 159, plus FFI's 3. A first regex missed
    the two "(1 fn)" rows and gave 160.
  - **Recorded as not done:**
    - the I-NG22 map row reads UNBUILT after review (it said PARTIAL
      first). The counter guarded is the client's local inode table; the
      persisted per-namespace counter and orphan handling are 19e (c),
      unbuilt.
    - `create_apply_response` refuses after the gateway has minted the
      composition. That leaves an orphan, as the existing EEXIST-race
      refusal there already does.
  - **Adversary review of #458: merge with follow-ups, nothing blocking.**
    Every claim reproduced: the unit replays, all five mutants are killed,
    and the figures 162 and 135/154 are correct.
    - **F1, Medium, records corrected:** "the overflow half WIRED" credited
      a counter I-NG22 does not describe. The FUSE table is in memory,
      restarts at 2 on every mount, and repeats inode numbers across
      remounts. The map row now reads UNBUILT, with an off-spec production
      caller.
    - **F2, Low, fixed:** the Spec docstring and the Rust doc comment
      misdescribed the call site. The client passes its *next* inode,
      hands that out, and steps. The docstring no longer claims freshness
      against the inode table; that invariant is unproven.
    - **F3, Low, fixed:** an exhausted create leaked one composition per
      retry, because the guard ran only after the gateway write.
      `create_build_request` now pre-checks it, the test pins that, and
      mutant `I-NG22-create-precheck` is killed.
    - Also from the review: kiseki-proto reaches the client through seven
      crates, not four (keymanager, log and transport too; transport
      depends on it unconditionally). In release the old panic was a
      process abort, since `panic = "abort"`.
- **Phase 19c, done 2026-12-20 (branch `parity/kernel-doc-truth`).** Doc
  only. No lemma, so the lemma gate does not move. Units 5
  (`inplace_block_extent_kernel`) and 8 (`inplace_client_ffi_kernel`)
  regenerate their receipts because the sources changed.
  - N16: `kiseki_ffi_check_slice_ptr`'s `# Safety` now states
    `FfiSliceSafetyPre`'s in-bounds condition.
  - `extent_end_saturating` no longer claims the receipt covers
    `overflow-checks = true`. It now credits the guard.
  - **A correction found while doing it:** the 2026-12-11 audit said
    release "matches" the receipts. It does not. Every profile, release
    included, has built with `overflow-checks = true` since the first
    commit. Every receipt records `"overflow_checks": false`.
    - `docs/architecture/formal-verification.md` claimed the proofs
      exclude "integer overflow traps". It now says they do not, and that
      shipped freedom from overflow traps rests on the hand audit.
  - **Owed, D37 (architect): capture the receipts with
    `overflow_checks: true`?** Doing so adds overflow `Assert` terminators
    to every unit's MIR, so all 24 proofs must discharge them. That is a
    campaign on the scale of Phase 19, not a doc pass. Until it is decided,
    "proven" means proven for the wrapping-arithmetic MIR.

- **Owner answers on D32 (2026-12-20), partial:**
  - **D32c, decided: yes.** Audit query results show the origin node.
    `AuditEvent` gains an `origin_node` field, set by the leader from the
    authenticated SAN (`#[serde(default)]`, so old records decode).
    Still open: whether tenant exports carry it, or only cluster-admin
    views.
  - **D32a, reopened as a question:** the owner asked whether the
    identity should be the node's FQDN (as `hostnamectl` reports it)
    instead of `node-<raft_id>`. Not decided.
  - **D32b, clarified, not decided:** a token bucket has two numbers, a
    sustained rate and a burst. The 2c design never said where the bucket
    sits.
  - **Transport, reopened:** the owner recalled routing audit sync over
    the control/management plane rather than the data plane. ADR-025's
    `SubmitControlCommand` (2026-12-15 amendment; fabric certificates
    only; reused by D28e for hold forwarding) is that path. The 2c
    architect pass chose an aux RPC on the ADR-041 Raft listener instead.
    Reopened for the owner.
  - **D29d (c), owner context:** per-tenant audit groups exist so the
    tenant control plane can see its tenant's audit. The owner asked
    whether filtering could do this instead. Not decided.

- **Owner decisions on audit sync and network planes (2026-12-20).**
  They supersede the "reopened" items in the entry above.
  - **D38a, transport: audit forwarding goes over the management plane,
    not the Raft port.** This replaces the 2c architect pass's aux RPC on
    the ADR-041 listener. It follows ADR-025's internal
    `SubmitControlCommand` pattern: fabric node certificates only, as a
    sibling RPC on the same service. It must reach the *audit* group's
    leader, which need not be the control-plane leader.
    - **Owner's condition:** there must also be a separate **tenant
      management endpoint**. The management and data planes must be
      partitionable onto separate VLAN/VXLAN segments.
    - **Checked, a prerequisite:** no management plane exists in code.
      The following all share one listener, `KISEKI_DATA_ADDR`
      (`runtime.rs:3969-3983`, bound at `:4245`):
      - `ControlService`;
      - `StorageAdminService`, including `SubmitControlCommand`;
      - the key, log and admin services;
      - cluster chunk transfer;
      - the native data API.
    - Its own address setting each: S3, NFS, portmap, the advisory pair,
      metrics, Raft and the pNFS DS.
    - **Bound to `0.0.0.0` whatever is configured** (review F9): the
      fabric TCP-framed listener at `data_port + offset`
      (`runtime.rs:3993`), and the native TCP-framed probe hard-coded to
      `0.0.0.0:9103` (`runtime.rs:4117`). VLAN partitioning needs both
      made bindable.
    - ADR-026's network table already puts `ControlService` and
      monitoring on an optional management network. I-A2 (Confirmed)
      already says the tenant audit export is "delivered on tenant VLAN".
      The code contradicts both. **Specs and the earlier ADR win; the
      code is wrong.**
    - **Owed, D38b (architect): the listener split.** Three bindable
      planes:
      - cluster management: cluster-admin and fabric-node certificates;
        `StorageAdminService`, the cluster `ControlService` APIs, and the
        audit forward;
      - tenant management: tenant-admin certificates; the tenant
        `ControlService` APIs and the tenant audit export;
      - data.
    - The design must settle:
      - which RPCs move;
      - the default when an address is unset (sharing is allowed in
        dev/test; whether production refuses to start). Refusing in
        production contradicts ADR-026:126 ("Management network is NOT
        required"), the earlier ADR, so that choice needs an ADR-026
        amendment, the owner's call (review F10);
      - client and e2e changes.
    - 2c-2 waits on D38b.
  - **D32a, decided:** the node's identity is its FQDN, as `hostnamectl`
    reports it.
    - The leader binds the caller's certificate name to the voter whose
      `KISEKI_RAFT_PEERS` host is that FQDN.
    - A peer listed by IP is allowed when `KISEKI_PROFILE` is `dev` or
      `test`. Production refuses to start.
  - **D32b, decided:** one token bucket per origin node, enforced at the
    leader. Its sustained rate and burst stay at the suggested defaults
    (1000/s, burst 2000), which are unmeasured.
    - Over the limit, the forward is refused. The audited action must
      then wait or fail: a record is never dropped (I-A1).
  - **D32c** (decided earlier today): query results show `origin_node`.
    Whether tenant exports show it is still open.
  - **D29d (c), decided: amend ADR-009.**
    - One physical audit Raft group, with a logical stream per tenant.
    - Each stream has its own *capture* watermark (D29d-a), so a tenant
      stream that falls behind blocks clean-up only for that tenant's
      data shards. One group being unavailable still blocks it for every
      tenant; the amendment lists that under "Given up" (review F6).
    - Each stream has its own retention, set by compliance tags.
    - Export is filtered (`include_in_tenant_export`, I-A2) and delivered
      on the tenant management endpoint (D38a).
    - This settles the conflict between ADR-009 and the code (the code
      has one group). The only stated rationale it gives up is scaling
      beyond one group.
    - The ADR-009 amendment is written, as an amendment, not a new ADR
      (2026-12-20, last section of ADR-009).
  - **Adversary review of the 19c branch: merge with follow-ups; every
    factual claim held** (24/24 receipts `overflow_checks: false`; one
    profile commit; the shared listener; ADR-026; the mirror). Text fixed:
    - F1/F2/F4: `formal-verification.md` now says exactly-pinned results
      cannot wrap, the rest rests on the 2026-12-11 audit (21 kernels; later
      appends unaudited), and names `panic = "abort"` too. The escalation
      correction says the same, and the workflow comment that assumed
      release lacks overflow checks is corrected.
    - F5/F6: the ADR-009 amendment moves to the end, cites the D29d-a
      note, and lists physical GC isolation under "Given up".
    - F7–F10: this record says *capture* watermark, drops the stale
      "Owed", names the two `0.0.0.0` listeners, and notes the ADR-026
      conflict.
    - **Deferred to D37:** `inplace_block_extent_kernel/Spec.lean:5-6`
      still says "(never trapping or wrapping)". Editing it regenerates
      the receipt; it goes with the D37 work.

- **D38b, architect design (2026-12-20), recorded before building.** This
  is a read-only pass; the full report was relayed to the owner.
  - **Planes:**
    - **Cluster management:** `StorageAdminService` (with
      `SubmitControlCommand` and a new `ForwardAuditEvent`),
      `ControlService`, `AdminService` and `KeyManagerService`.
    - **Tenant management:** `ControlService` restricted to its 8
      tenant-callable RPCs, plus `AuditExportService`. That service has
      **no server implementation** today.
    - **Data:** `GatewayDataService`, `ClusterChunkService` and
      `LogService`.
    - Only `ControlService` serves two planes. The HTTP admin surface
      (axum, `KISEKI_METRICS_ADDR`) is already separately bindable and
      belongs to cluster management.
  - **Configuration:**
    - New settings `KISEKI_MGMT_ADDR`, `KISEKI_TENANT_MGMT_ADDR` and
      `KISEKI_MGMT_PEERS`. The peers setting defaults to the fabric peers.
    - **Unset ⇒ the plane mounts on the data router, as today,** so no
      client breaks. That honours ADR-026.
    - `KISEKI_NATIVE_TCP_ADDR` is already specified by ADR-042:298; the
      code ignores it, and both harnesses set it.
  - **Audit forward:** a follower reads the audit-group leader id from its
    own Raft handle and maps it through `KISEKI_MGMT_PEERS`.
    `OpenRaftAuditStore` needs a `current_leader` accessor.
  - **Slices:**
    - S0: bind the two `0.0.0.0` listeners.
    - S1: the cluster management plane.
    - S2: handshake roles. S1 and S2 together unblock 2c-2.
    - S3: 2c-2.
    - S4: the tenant plane.
    - S5: e2e and per-node PKI, which is 2c-3.
  - **Owed owner decisions (D38c), each with the architect's
    recommendation:**
    - (a) unset in production: share and warn, with no ADR-026
      amendment;
    - (b) tenant endpoints: a list, with optional `org=addr` pinning per
      tenant VLAN;
    - (c) cluster admins on the tenant plane: no;
    - (d) the FQDN's certificate field: `spiffe://cluster/fabric/<fqdn>`,
      exactly one;
    - (e) the 2c-1 Raft-listener aux dispatch: retire it after S3.
- **Data-port authorization (2026-12-20, branch `parity/data-port-authz`):**
  the D38b pass found that `AdminService` snapshots and all of
  `LogService` checked no caller on the data listener, which admits
  tenant certificates. The LogService half is Phase D's D-ADV-1, open
  since then. The adversary review found a third that the D38b pass did
  not cover: the node's own `KeyManagerService`, through which a tenant
  certificate could call `RotateSystemKey`.
  - Lemma: I-Auth1 / I-T1 (refinements). The gate does not move.
  - With TLS all three are now guarded:
    - `LogService`: fabric node certificates only;
    - `AdminService`: cluster admin only;
    - `KeyManagerService`: the keyserver's role table (rotation needs a
      keyserver certificate).
  - Five tests and six mutants, all killed. The guard mutant first
    survived the first test.
  - Adversary review: merge with follow-ups, all applied.
  - **The runtime mounting is pinned at Tier 2.** An `@integration`
    mTLS scenario refuses a tenant certificate on all three services and
    admits a fabric node and a cluster admin. Three mounting mutants are
    killed (follow-up branch `parity/data-port-authz-bdd`).
  - **Found:** the append forwarder dials plaintext, so it cannot reach a
    leader on a TLS cluster.
  - **Not built:** a per-tenant check inside `LogService`.
  - See `specs/escalations/2026-12-20-snapshot-and-log-rpcs-check-no-caller.md`.
- **D38c answered (owner, 2026-12-20).** Each answer carries the check run
  before recording it.
  - (a) **Unset in production: share and warn.** No ADR-026 amendment.
  - (b) **Tenant endpoints: a list, with optional `org=addr` pinning** per
    tenant VLAN or VXLAN.
  - (c) **Cluster admins stay off the tenant plane.** Checked: nothing is
    lost.
    - Every tenant-callable `ControlService` RPC also admits the cluster
      admin (`require_admin_or_tenant`, `require_admin_or_any_tenant`,
      `kiseki-control/src/grpc/authz.rs:56-88`). `ControlService` is
      served whole on the cluster plane.
    - `AuditExportService` is tenant-only by its own proto: "Delivered on
      tenant VLAN per I-A2" (`audit.proto:9-13`).
  - (d) **Node identity `spiffe://cluster/fabric/<fqdn>`, exactly one per
    certificate.** Checked: an FQDN is legal there.
    - RFC 1123 host names use letters, digits, `-` and `.`. All are
      unreserved URI characters and inside the SPIFFE path-segment set
      `[A-Za-z0-9.-_]`.
    - An internationalised name goes in as its ASCII A-label (`xn--…`).
    - Two rules to build: lower-case the FQDN, since DNS is
      case-insensitive but SPIFFE paths are not, and strip a trailing
      root dot.
    - **Found:** `SpiffeId::parse` (`kiseki-transport/src/spiffe.rs:20-42`)
      validates no characters, and silently drops empty segments, so
      `spiffe://cluster/fabric//node-1` reads as `fabric/node-1`. That is
      laxer than the SPIFFE spec. Owed, with S2.
  - (e) **Retire the 2c-1 aux dispatch after S3.** Checked: only the
    authenticated half goes.
    - `register_aux_authenticated` (`kiseki-raft/src/tcp_transport.rs:1647`)
      has no production caller; only its own tests use it.
    - The plain `register_aux` carries intent sync and consumer positions
      (`kiseki-log/src/raft_shard_store.rs:501`, `intent_sync.rs`) and
      stays.
- **D38b S0 re-scoped before building (2026-12-20).** The design's two
  premises were checked against the code; one was wrong and the other is
  not safe alone.
  - **`KISEKI_NATIVE_TCP_ADDR` is honoured, not ignored.**
    `TcpFramedProbe::new` reads it (`kiseki-gateway/src/native/tcp_framed/probe.rs:33-38`;
    `disabled` disqualifies). The spawn arm binds the address the probe
    returns (`kiseki-server/src/runtime.rs:4191-4213`). The literal at
    `:4117` is only the ADR-042 §2.2 default. Nothing to build.
  - **The fabric TCP listener's `0.0.0.0` bind (`runtime.rs:3992-3995`)
    cannot be narrowed alone.**
    - Peers dial a node's fabric at its *Raft* host plus the fabric
      port (`fabric_addr_from_raft_peer`, `:233`; `derive_tcp_fabric_addr`,
      `:2090`).
    - If `KISEKI_DATA_ADDR` binds an IP other than the Raft host, the
      gRPC fabric on `data_addr` is already unreachable. The TCP fabric
      works only because it binds every interface.
    - Binding it to `data_addr.ip()` would break the one working fabric
      path in that configuration.
    - The underlying defect: the fabric is a data-plane service dialled
      at a Raft address. **Moved into S1,** which introduces per-plane
      peer lists (`KISEKI_MGMT_PEERS`). The fabric peers come from the
      data-plane list (`KISEKI_PEER_DATA_ADDRS` already exists for the
      gateway proxy), and the bind narrows with that change.
    - Not a security hole meanwhile: under TLS the fabric listener admits
      fabric node certificates only.
  - S0 therefore ships nothing. The next slice is S1.
- **D38b S1 built (2026-12-20, branch `parity/mgmt-plane-s1`):** the
  cluster management listener.
  - **`KISEKI_MGMT_ADDR`.** When set, `ControlService`,
    `KeyManagerService`, `AdminService` and `StorageAdminService` serve on
    their own listener, with the same TLS and the same per-service guards.
  - **Unset:** they share the data listener with a warning (D38c-a).
  - **Refused:** an address equal to `KISEKI_DATA_ADDR`.
  - `LogService` and the fabric stay on the data listener.
  - **Tests:**
    - config unit test `mgmt_addr_is_optional_distinct_and_parsed`;
    - `@integration` scenario "A separate management listener takes the
      cluster management services". A cluster admin reads
      `ClusterStatus` on the management port; the data port answers
      `UNIMPLEMENTED` for StorageAdmin and KeyManager; a tenant is still
      refused rotation there; a fabric node still reaches `LogService` on
      the data port.
  - **Mutants**, all killed: `D38b-mgmt-addr-honoured`,
    `D38b-mgmt-keeps-key-guard`, `D38b-mgmt-addr-distinct`.
  - **Unset path re-run:** the data-port scenario and the SRE scenario
    still pass.
  - **Not in S1:**
    - the per-plane fabric peer list moved here from S0, now S1b;
    - `KISEKI_MGMT_PEERS` and `ForwardAuditEvent`, which go with S3;
    - the tenant plane, S4.
  - **Adversary review: merge with follow-ups.** Its first finding (F1,
    HIGH) was that **internal** callers broke, not only external clients:
    - With the variable set, node-to-node admin forwarding still dialled
      each peer's *data* port (`fabric_peers`), which no longer serves
      `StorageAdminService`. Affected: retention holds from a follower
      (`hold_registry.rs`), and split and merge from a non-leader
      (`storage_admin.rs`).
    - **Fixed in S1:** `KISEKI_MGMT_PEERS` (the design's management peer
      list, pulled forward from S3). `config::admin_forward_peers` uses
      it when `KISEKI_MGMT_ADDR` is set, and a node refuses to start if a
      Raft voter is missing from it. Both forwarders take that list.
    - **Reproduced first:** the new 3-node scenario failed three times
      against a stale binary without the fix ("forwarded to node-1, not
      confirmed", tonic's bare `UNIMPLEMENTED`), then passed with it.
  - **Review follow-ups:**
    - F2: the web UI's local StorageAdmin bridges dial the management
      listener, at its own IP unless it is unspecified
      (`local_admin_endpoint_url`).
    - F4: the management listener now drains on the data listener's
      shutdown, through a watch channel.
    - F6: the 1-node scenario uses a harness-reserved port. The harness
      reserves a 10th port per node, `grpc_mgmt`.
    - F3: the docs now name `KISEKI_MGMT_PEERS` and stop calling the
      setting recommended.
  - **Added tests:**
    - unit tests `admin_forwarding_follows_the_management_listener` and
      `local_admin_endpoint_follows_the_management_listener`;
    - `@integration @multi-node` scenario "With management listeners a
      follower forwards retention holds over the management plane".
  - **Added mutants**, all killed: `D38b-hold-forward-uses-mgmt-peers`,
    `D38b-mgmt-peers-cover-voters`, `D38b-ui-dials-mgmt`.
  - **Still not pinned:**
    - split and merge forwarding, which takes the same `admin_peers`
      value but has no scenario of its own;
    - F4's drain on shutdown;
    - F5: a management listener that fails after binding is only logged.
  - **External clients** (`kiseki-admin`, the harnesses' existing steps)
    still dial what they are given. A deployment that sets the variable
    must point them at it.
  - Lemma: none moves. This is the ADR-026 layer, not a theorem lemma.
- **D38b S2 built (2026-12-20, branch `parity/spiffe-strict-s2`):** strict
  SPIFFE IDs and node names. This closes the D38c-d "Found" item.
  - **The SPIFFE ID standard's grammar**
    (`kiseki-transport/src/spiffe.rs`, `SpiffeId::parse`):
    - the scheme is exactly `spiffe://`;
    - the trust domain uses only `a-z 0-9 . - _`;
    - each path segment is non-empty, uses only `A-Za-z0-9 . - _`, and is
      not `.` or `..`;
    - no percent-encoding, query or fragment;
    - at most 2048 bytes.
    - Before, nothing was checked and empty segments were dropped, so
      `spiffe://cluster/fabric//node-1` read as `fabric/node-1`.
    - The verified `spiffe_domain_and_path_nonempty` kernel is still
      called, and no kernel moved.
  - **Node names** (`roles::is_node_name`, D32a, D38c-d):
    - a fabric id must be a lower-case RFC 1123 host name: labels of
      1–63 bytes, no hyphen at either edge, at most 253 bytes, no trailing
      root dot;
    - upper case is refused, not folded;
    - other roles keep any SPIFFE-legal id;
    - `unique_cluster_role_id` counts a malformed fabric URI, so a
      certificate carrying one beside a good one has no unique id.
    - An IPv4 literal passes the name rule. Production refusing it (D32a)
      belongs where the identity is bound to a voter, in S3 (2c-2).
  - **Tests:** `malformed_ids_are_refused` (12 malformed forms plus the
    length limit) failed first, and `a_fabric_id_must_be_a_lower_case_host_name`.
  - **Mutants:**
    - new, all killed: `D38c-spiffe-no-empty-segment`,
      `-spiffe-domain-charset`, `-fabric-id-lower-case`,
      `-bad-fabric-uri-is-ambiguous`;
    - `D29a-2c1-san-unique` and `D29a-2c1-unique-role`, regenerated
      after the refactor, are still killed.
  - **Regression:** 2,949 fast workspace tests and 132 `kiseki-chunk-cluster`
    tests pass. The data-port mTLS scenario and the fabric-port
    tenant-certificate scenario pass.
  - The test PKI (BDD and e2e) already issues lower-case fabric ids
    (`node-N`, `kiseki-nodeN`).
  - **Adversary review: merge with follow-ups.** The grammar matched the
    SPIFFE ID standard on every point checked, and no test or e2e
    certificate is newly refused.
    - F1: the 253-byte name limit was unpinned. Its "over-length" case was
      refused for an empty label, and removing the limit survived. Now
      pinned at 253 accepted and 254 refused, with mutant
      `D38c-node-name-253` killed.
    - F2: the 2048-byte boundary was unpinned (`>` to `>=` survived). Now
      pinned at 2048 accepted and 2049 refused, with mutant
      `D38c-spiffe-2048-boundary` killed.
    - **F5, a departure from D38c-d recorded here:** D38c-d said to
      lower-case the FQDN and strip a trailing dot. The code **refuses**
      both instead, so one host cannot hold two identities. Normalising
      therefore moves to **certificate issuance** (`hostnamectl` can
      report mixed case) and to S3's comparison against the
      `KISEKI_RAFT_PEERS` host.
    - **F3, owed to S3:** these all pass `is_node_name` but are IPv4
      addresses to glibc and Rust's resolver fallback: `127.1`,
      `0x7f.0.0.1`, `010.0.0.1` (octal), `2130706433`, `10.0.0.07`. S3's
      voter binding must not lean on the name rule. The review's
      suggestion: refuse an all-numeric last label for a name, and accept
      an IP (dev and test only, D32a) as a separately parsed, canonical
      `Ipv4Addr`. Not done here, because test PKI and docs use numeric
      ids (`fabric/9`, `fabric/1`).
    - **F4, pre-existing:** the tenant parsers disagree. `tenant_identity`
      accepts five spellings of one UUID, braced and `urn:uuid:` forms
      included. The gateway's `canonical_san` compares bytes and accepts
      `%2F` and non-UUID ids, and does not refuse a tenant certificate
      that also carries a `spiffe://cluster/…` URI. No tenant path calls
      `SpiffeId::parse`, so S2 neither causes nor fixes this. Owed: one
      tenant-SAN parser (I-NG21, I-Auth3).
    - **F6, pre-existing:** `cluster_role_id`, the role check used by
      Raft, the fabric and the keymanager, still returns the first good id
      beside a malformed one. Only `unique_cluster_role_id`, the identity
      binding, treats that as ambiguity. This is consistent with the
      design but not uniform.
    - **Process note:** the reviewer's scratch `rsync` copied `.gcp-build`,
      which holds the GCP SSH key, into the session scratchpad. It deleted
      the copy at once, and none remains (checked). Future review briefs
      exclude `.gcp-build`.
- **D38b S3 (D29a 2c-2), architect design (2026-12-20), recorded before
  building.**
  - **The premise was wrong: no audit Raft group runs in production.**
    `runtime.rs:1471` builds one in-memory `AuditLog` per node, and
    nothing in `kiseki-server` builds `OpenRaftAuditStore`. Swapping it in
    is step 2d. So S3 builds the RPC, binding, limiter and client, but
    nothing calls them in production until 2d. The 3-node BDD scenario
    moves to 2d.
  - **RPC:** `ForwardAuditEvent` on StorageAdminService, a sibling of
    `SubmitControlCommand`, fabric certificates only.
    - It carries no origin field. The leader takes the origin from the
      caller's authenticated SAN.
    - The event type is a closed enum; UNSPECIFIED or unknown is refused.
    - ADR-025 gets an amendment (27 → 28 RPCs).
  - **Leader handler, in order:** require mTLS; `unique_cluster_role_id`;
    bind the SAN to exactly one current voter; check it is the leader (a
    non-leader answers UNAVAILABLE and never proxies); validate fields;
    the D32b token bucket; `append_from`. A replay answers `applied=false`.
  - **SAN-to-voter binding (pure):**
    - IPv4 only when `parse::<Ipv4Addr>()` round-trips to the same text.
    - A name whose last label is all digits or `0x…` is IP-like and
      refused in every profile. This closes the S2 review's F3.
    - Peer hosts from `KISEKI_RAFT_PEERS` are lower-cased and lose one
      trailing dot (S2 F5). A bracketed (IPv6) host never binds.
    - Name never equals IP, and DNS is never consulted.
    - Zero matches or more than one is refused. Production refuses an IP
      identity.
    - The decision becomes a kernel, `fabric_binding_admitted(matches,
      is_ip, production)`, in unit 21.
  - **Client:** `AuditForwarder`.
    - One `OriginSequence` value per event, the same on every retry,
      until a 15 s deadline, then `Unavailable`.
    - It uses a TLS connector that **requires the server's fabric role**.
      `open_admin_channel` checks only the hostname, so a non-node at the
      leader's address could acknowledge an uncommitted record (I-A1).
    - `OpenRaftAuditStore` gains `current_leader`, `voter_ids` and
      `append_from`.
  - **Defect designed out:** `ORIGIN_WINDOW = 4096` is smaller than one
    origin's output within the retry horizon under D32b (1000 × 15 + 2000
    = 17,000). A late retry would fall out of the window and apply twice.
    Raised to 32768, with a `const` assertion. D31c was an architect
    default, so this is recorded, not asked.
  - **D32c:** `AuditEvent.origin_node` (`#[serde(default)]`), set only
    by the store from `AppendEventFrom`. It shows in the cluster-admin
    JSON and the CLI. No proto change in S3.
  - **Slices:**
    - S3a: the binding module and kernel.
    - S3b: startup verdicts (production IP voter, duplicates, the node
      binding to its own certificate).
    - S3c: store API, `origin_node`, window.
    - S3d: proto, guard, handler, token bucket.
    - S3e: `AuditForwarder` and a crate-level 3-node mTLS test.
    - S3f: retire the 2c-1 authenticated aux dispatch (D38c-e).
  - **Architect defaults, recorded:** only voters may forward; the D32b
    numbers are constants; the IP check is skipped for a single voter;
    the window is 32768.
  - **D39, decided by the owner 2026-12-20** (all five recommendations
    accepted as stated below):
    - **D39a = (B):** a `declared_origin` is honoured only on plaintext,
      and only when `KISEKI_PROFILE` is `dev` or `test`. Production always
      takes the origin from the verified certificate, and a production
      plaintext forward is refused.
    - **D39b:** the 3-node forwarding BDD lands with 2d.
    - **D39c:** the production IP refusal lands with the GCP scripts
      moving to FQDNs, in the same change.
    - **D39d:** tenant audit exports omit `origin_node`. Cluster-admin
      query results show it (D32c).
    - **D39e:** `origin_node` is the authenticated FQDN, not the Raft id.
      `AppendEventFrom` carries it (S3c).
    - S3b, S3c and then 2d are unblocked.
  - **Owed owner decisions (D39)**, as they were put (kept for the record):
    - **D39a**, plaintext multi-node audit after 2d: (A) TLS required,
      (B) a `declared_origin` honoured only on plaintext in dev/test, or
      (C) followers keep audit local. Recommend (B). **Blocks 2d.**
    - **D39b**, where the 3-node BDD lands: recommend with 2d.
    - **D39c**, when the production IP refusal lands: recommend with the
      GCP script moving to FQDNs. **Gates S3b.**
    - **D39d** (D32c remainder): do tenant exports carry `origin_node`?
      Recommend no.
    - **D39e**: is `origin_node` the Raft id or the authenticated FQDN?
      Recommend the FQDN. **Must be settled before S3c**, while changing
      `AppendEventFrom` is still free.
    - None of these blocks S3a, S3d, S3e or S3f.
- **D38b S3a built (2026-12-20, branch `parity/audit-forward-s3a`):** a
  fabric certificate's node id is bound to exactly one Raft voter.
  - `kiseki-transport/src/fabric_binding.rs`: `classify_identity`,
    `classify_peer_host` and `bind_fabric_identity`, as designed above:
    - canonical IPv4 or a name;
    - IP-like names refused in every profile;
    - peer hosts lower-cased with one trailing dot stripped, a numeric port
      required, and a bracketed host that must be IPv6, which never binds;
    - a name never equals an address, and DNS is never consulted;
    - any malformed peer refuses the whole binding.
  - **New verified kernel `spiffe_san_kernel::fabric_binding_admitted`**
    (unit 21, now 9 fns; 163 verified functions in all), with
    `SatisfiesIAuth1FabricBinding` (an iff), `fabric_binding_nonvacuous` and
    `Proof.lean` §9. The unit verified alone and in the full `make
    verify-lean` (rc=0): 0 sorry, axioms `[propext]`. Only unit 21's
    receipt changes.
    - **What the proof covers:** the counting decision only.
      Classification, normalisation and matching are tested Rust, not
      mechanized. Nothing here proves I-Auth1, and the README row adds no
      claim.
  - **Tests:** four tests, failing first against a stub.
  - **Mutants, all killed:** `D38b-S3a-ip-like-name`, `-peer-host-fold`,
    `-peer-trailing-dot`, `-bad-peer-skipped`, `-kernel-ambiguous`,
    `-kernel-ip-production`, `-peer-port-numeric`, `-peer-bracket-ipv6`.
    - The IPv4 round-trip mutant is **equivalent**, so its patch was
      deleted. rustc 1.100's `Ipv4Addr` parser rejects every non-canonical
      form (`010.0.0.1`, `127.1`, `0x7f.0.0.1`, `2130706433`, `10.0.0.07`),
      checked by a probe. Any such text also has an all-digit last label.
      The check stays as a guard against a parser change.
  - **Kernel coverage 136/155, with a gate defect.** The gate counts
    `fabric_binding_admitted` as live. Its only caller,
    `bind_fabric_identity`, has no production caller until S3d.
    `kernel-coverage.py`'s `wrapper_is_live` treats any module-level `use`
    as a live wrapper. Five kernels are live only that way:
    `can_remove_device_state`, `fabric_binding_admitted`,
    `can_promote_caught_up_learner`, `shard_code_accepts_writes`,
    `is_consumer_stalled`. See
    `specs/escalations/2026-12-20-kernel-coverage-counts-a-module-use-as-a-live-wrapper.md`.
  - **Adversary review: merge with follow-ups.**
    - It found no binding-correctness defect and nothing wrong in the
      proof, after 24 identity probes and 20 peer probes.
    - F2, lenient peer parsing (three surviving mutants: `trim_end_matches`,
      `split_once`, `contains('[')`): fixed. A numeric port is now
      required, a bracketed non-IPv6 host is refused rather than skipped,
      and the inputs are tests.
    - **F1, owed to S3e and 2d:** an all-loopback cluster can never bind.
      The harness lists every voter as `127.0.0.1`, so the result is
      `Ambiguous`. The forwarder's 3-node tests need distinct per-node
      addresses (`127.0.0.N`, as the architect proposed) or names.
    - **F3, owed to S3b and S3d:** one bad peer refuses every binding. The
      S3b startup verdict must refuse a bad host at boot (today
      `config.rs:304` silently drops a malformed entry). If S3d reads
      voters from Raft membership, `add_voter` addresses need the same
      check.
    - F5: the counting-only scope of the proof, recorded above.
    - F6, pre-existing: the README's per-unit "(N fns)" figures sum to
      160 against the 163 headline. Not chased here.
- **D38b S3d built (2026-12-20, branch `parity/audit-forward-s3d`):** the
  leader side of audit forwarding. Nothing mounts it in production until
  step 2d.
  - **Proto:**
    - `StorageAdminService.ForwardAuditEvent`;
    - a closed `ForwardedAuditEventType` with 19 values, one per
      `AuditEventType`;
    - the request carries `origin_seq`, type, tenant (empty or 16 bytes),
      actor, description and a `DeltaTimestamp`, and **no origin**;
    - the response carries `applied`, which is false for a duplicate.
    - `storage_admin.proto` now imports `common.proto`.
    - The ADR-025 amendment (2026-12-20) takes the surface to 28 RPCs.
  - **Guard:** `authorize` admits fabric certificates only for
    `FORWARD_AUDIT_EVENT`, as it does for `SubmitControlCommand`.
  - **Handler:** `kiseki-server/src/audit_forward.rs`,
    `AuditForwardHandler::handle`, steps 1–7 of the S3 design:
    - mTLS required;
    - `unique_cluster_role_id`;
    - `bind_fabric_identity` against the sink's current voters, with the
      profile's IP rule;
    - leader-only, never proxying;
    - field validation (actor ≤ 256 B, description ≤ 4096 B, a complete
      timestamp, clock quality not UNSPECIFIED);
    - a per-origin token bucket (D32b constants, 1000/s and burst 2000;
      buckets exist only for bound voters);
    - `append_from` with the bound origin `{raft_id, fabric_id}`. The HLC
      node id is overwritten with the bound origin.
  - The store is behind the `AuditForwardSink` trait. Its replicated
    implementation is S3c. `ForwardOrigin` carries both the Raft id and
    the fabric id, so D39e stays open. (D39e was decided later the same day:
    the FQDN. S3c keys on `fabric_id`.)
  - The service method refuses with FAILED_PRECONDITION when no handler is
    mounted. Otherwise it passes the TLS leaf, or `None` on plaintext,
    which the handler refuses.
  - **Tests:** nine in `audit_forward`, plus
    `forward_audit_event_needs_a_handler_and_a_client_certificate` and
    `forward_audit_event_guard_admits_fabric_nodes_only`. The seven handler
    tests failed first against a stub. The enum and bucket helpers were
    written with their tests and rely on mutants instead.
  - **Mutants, all killed:** `D38b-S3d-handler-unique`, `-origin-from-san`,
    `-leader-only`, `-closed-enum`, `-rate-limit`, `-burst-cap`,
    `-tenant-len`, `-duplicate-reported`, `-hlc-origin`,
    `-bind-before-limit`, `-guard-fabric-only`.
    - `-plaintext-refused` (an empty leaf instead of `None`) is
      equivalent: empty bytes never parse as a certificate, so the patch
      was dropped.
  - **Not done here (owed):**
    - the token-bucket kernel the architect suggested for unit 17. The
      bucket is tested Rust;
    - the `RefusingAudit`-style wiring into the runtime (2d);
    - the client (S3e).
  - **Adversary review of S3d: merge with follow-ups.** Nothing lets a
    caller get a record attributed to another node or voter. `peer_leaf`'s
    `certs.first()` is the leaf (tonic 0.14.6 passes rustls
    `peer_certificates()` through, leaf first).
    - **F1, fixed:** `wall.timezone` was unbounded, so a bound voter could
      commit about 4 MiB per record into the immutable log. Now capped at
      `MAX_TIMEZONE_BYTES = 64`, with mutant `D38b-S3d-timezone-cap`.
    - **F2, fixed:** an out-of-order `now` moved the bucket's clock back
      and refilled one interval twice. A probe admitted 22,000 in one
      second against a 3,000 bound. Now `last = max(last, now)`, with test
      `an_out_of_order_instant_does_not_refill_twice` (failed first) and
      mutant `D38b-S3d-clock-monotonic`.
    - **F3, fixed:** five hand-written mutants survived every test: tenant
      byte order, HLC time zeroed, wall time zeroed, description dropped,
      and clock quality swapped. The tests now pin the full timestamp, the
      description, a 16-byte tenant id with distinct bytes, and each
      quality. Mutants `-tenant-byte-order`, `-description-kept`,
      `-hlc-time-kept`, `-wall-kept` and `-quality-map` are killed.
    - **F4, owed to S3e:** a retry of an already-applied key still spends
      a token, because the limiter runs before `append_from`. Under
      backpressure, a retry of a committed record is refused near the 15 s
      deadline. S3e must either treat RESOURCE_EXHAUSTED as back-off
      within the deadline, or the leader checks for a duplicate before
      charging. Invalid requests cost no token: they cost CPU only, which
      is accepted.
    - **F5, records:**
      - Buckets are keyed by Raft id and never pruned. They are bounded by
        every Raft id that has ever bound, not by the current voters; the
        doc comment is corrected.
      - The limiter is per leader instance, so each election hands every
        origin a fresh burst. Within the 15 s horizon, one origin can apply
        up to 15,000 + 2,000(k + 1) records over k elections. That exceeds
        the planned `ORIGIN_WINDOW = 32768` at k ≥ 8. S3c must state this
        bound or size for it.
- **D38b S3e-1 built (2026-12-20, branch `parity/audit-forward-s3e`):** the
  follower side's retry policy. `AuditForwarder::commit` is in
  `kiseki-server/src/audit_forward.rs`.
  - **One `OriginSequence` value per event,** taken before the first
    attempt and the same on every retry, so a retry of an applied event is
    a duplicate, never a second record.
  - **Where the event goes:**
    - leader is this node: a local `append_from` with this node's origin;
    - leader is another node: `ForwardTransport::forward`, with each
      attempt bounded by `min(attempt_timeout, remaining)`;
    - no leader: wait, then re-read.
  - **Retry classes:** retry on UNAVAILABLE, RESOURCE_EXHAUSTED,
    DEADLINE_EXCEEDED, ABORTED, UNKNOWN and CANCELLED; any other code is a
    final `Refused`.
  - **The review's F4 is settled here:** a retry refused as
    RESOURCE_EXHAUSTED backs off and retries within the deadline. The
    leader does not check for a duplicate before charging.
  - `applied = false` counts as a commit (`Appended::Duplicate`).
  - **At the deadline (15 s by default): `ForwardFailure::Unavailable`,**
    which maps to `AuditError::Unavailable`, so the audited action fails
    (I-A1). The `AuditOps` coupling lands in 2d.
  - **Tests:** seven in `forwarder_tests`; six failed first against a
    stub.
  - **Mutants, all killed:** `D38b-S3e-same-origin-key`, `-deadline-fails`,
    `-refusal-final`, `-duplicate-is-commit`, `-local-origin`,
    `-attempt-bounded`, `-exhausted-retried`, `-not-leader-retried`,
    `-tenant-bytes`.
  - **Known gap:** the leader's own local appends bypass the handler's
    limiter, so D32b's "per origin, the leader included" is not enforced
    for the leader. That matters for the S3c `ORIGIN_WINDOW` bound.
- **D38b S3e-2 built (2026-12-20, same branch):** `GrpcForwardTransport`,
  the production `ForwardTransport`.
  - It sends `ForwardAuditEvent` to the leader's management address, taken
    from `config::admin_forward_peers` and keyed by Raft id.
  - It uses a connector built from `client_config_requiring_server_role`
    with `ROLE_FABRIC`, the same pattern as the keyserver client. A server
    whose certificate lacks the fabric role fails the handshake, so it can
    never acknowledge a record. `open_admin_channel` checks only the host
    name, so it is not used here.
  - There is one lazy channel per leader, and each request carries the
    attempt timeout.
  - `tower` (moved from dev-dependencies) and `hyper-util` become runtime
    dependencies of `kiseki-server`. Both are already in the lockfile
    through `kiseki-keymanager`.
  - **Tests, over a real mTLS listener** (`grpc_tls::incoming`, as
    production uses):
    - `a_follower_forwards_over_mtls_and_is_bound_to_its_voter`: the
      leader binds the follower's `n3.example.org` to voter 3, a retry is a
      duplicate, and an unknown voter is UNAVAILABLE;
    - `a_server_without_the_fabric_role_cannot_acknowledge`: a
      tenant-certificate server at the leader's address is refused at the
      handshake, as a retryable error, and its sink stays empty.
    - Both passed when first run. They were not written failing first;
      mutants `D38b-S3e-server-role` (a hostname-only connector) and
      `-leader-address` (any peer's address) show they detect the
      property. Both are killed.
  - **Not covered:** the attempt timeout reaching the wire
    (`set_timeout`), and channel eviction after a failure (a lazy channel
    reconnects by itself). There is no 3-node test yet: it needs the
    audit group in the runtime (2d) and distinct loopback identities (S3a
    review F1).
  - **Adversary review of S3e: merge with follow-ups.** Nothing in it
    commits an event twice or reports a commit that did not happen, given
    the 2d preconditions below.
    - **F1, fixed:** the deadline did not bound the local path. A hung
      `current_leader` or local `append_from` blocked `commit` past a
      300 ms deadline, so a leader without quorum would block the audited
      action rather than fail it (I-A1). Both awaits are now bounded by
      what remains.
    - **F2, fixed:** a remote attempt was not bounded while connecting.
      The fixed 3 s `connect_timeout` ran before the `grpc-timeout`
      started, so `commit` could overrun by about 3 s. Each attempt is now
      wrapped in `tokio::time::timeout(attempt)`, and a timeout is a
      retryable DEADLINE_EXCEEDED.
      - Test: `the_deadline_bounds_every_await`, which failed first,
        covering a hung lookup, a hung local append, and a transport that
        never answers.
      - Mutants: `-lookup-bounded`, `-local-append-bounded`,
        `-forward-bounded`.
    - **F3, fixed:** surviving mutants. UNKNOWN (a connect timeout) and
      CANCELLED (a client-side `grpc-timeout`) were unpinned. Also
      unpinned: the deadline doubled, the backoff deleted, and the attempt
      ignoring what remains.
      - The tests now pin all retry classes, the deadline to within 150 ms,
        fewer than 120 attempts in 300 ms, and an attempt shorter than
        `attempt_timeout` near the deadline.
      - Mutants: `-unknown-retried`, `-cancelled-retried`,
        `-deadline-exact`, `-backoff`, `-attempt-remaining`.
    - **F4, fixed:** INTERNAL was final. tonic maps an h2 reset or GOAWAY
      to INTERNAL, so it is now retried with the same key. Mutant:
      `-internal-retried`.
    - **F5, fixed:** a malformed peer address was retried for 15 s per
      event. `GrpcForwardTransport::new` now refuses an address with no
      numeric port, an unbracketed IPv6 host, or a host that is no server
      name. Test: `malformed_peer_addresses_are_refused_at_construction`.
      Mutant: `-address-validated`.
    - **F6, records:** two S3e-1 statements were true only after F1 and F2:
      "each attempt bounded by `min(attempt_timeout, remaining)`" and "at
      the deadline … Unavailable". The retry-class list was not fully
      tested until F3. All three hold now.
    - **F7, preconditions 2d must meet** (not defects here):
      - (a) The forwarder's `origin.raft_id` must equal the id the
        leader's binding derives from this node's certificate. Otherwise a
        local attempt and a forwarded attempt of one event, either side of
        a leadership move, key under different origins and give two
        records. S3b's startup self-binding check enforces this, so **S3b
        before 2d**.
      - (b) `ORIGIN_WINDOW` is still 4096, so **S3c before 2d**. The
        leader's local path bypasses the limiter, so its rate is unbounded
        in the window arithmetic.
      - (c) FAILED_PRECONDITION ("no audit group on this node") is final.
        That is correct only if 2d mounts the handler before the node can
        become audit leader.
      - (d) The caller of `commit` must not call it again on `Err`: a
        second call takes a new key and can commit the event twice.
      - (e) A `Refused` or `Unavailable` that follows a timed-out attempt
        can leave a committed record for an action that then fails. This
        fails closed and is accepted.
    - **F8, information:** the server's fabric id is not bound to the
      dialled leader id. Hostname verification is kept
      (`RoleServerVerifier` wraps `WebPkiServerVerifier`), and a non-leader
      answers UNAVAILABLE itself. The e2e rig's shared three-URI
      certificate lets any node pass for any other there; S5 (per-node
      PKI) fixes it.
- **D38b S3e merged (#467, 2026-12-20).**
- **D38b S3f built (2026-12-20, branch `parity/retire-aux-auth-s3f`):**
  the D29a 2c-1 authenticated aux dispatch is retired, per D38c answer 5.
  - Removed from `kiseki-raft/src/tcp_transport.rs`:
    - the types `PeerCert` and `AuthenticatedDispatch`;
    - the `authenticated_aux` registry map;
    - `register_aux_authenticated` and `unregister_aux_authenticated`;
    - the per-connection leaf capture at the TLS handshake;
    - the fall-through to the authenticated dispatcher in
      `serve_aux_mux_request`, which serves the plain `aux` dispatcher
      only again.
  - Nothing outside the file called any of it (checked by grep across
    `crates/`). Audit forwarding now rides gRPC `ForwardAuditEvent`
    (S3d, S3e), whose handler reads the certificate from tonic.
  - **Tests:**
    - Removed: `an_authenticated_aux_handler_sees_the_callers_certificate`,
      `two_callers_on_one_listener_keep_their_own_identities`,
      `a_v2_frame_never_reaches_an_authenticated_handler`,
      `the_plain_aux_dispatcher_is_consulted_first`, and the `cert_echo`
      helper.
    - Added: `the_aux_mux_path_serves_over_mtls`, so the TLS multiplexed
      aux path keeps a test (two client identities, one listener).
    - `kiseki-raft`: 97/97 pass.
  - **Mutants:**
    - `D29a-2c1-peer-cert` and `-chain-end` are deleted with the code
      they mutated.
    - New: `D38b-S3f-mux-serves-aux` (the mux path ignores the aux
      dispatcher), killed by 5 tests.
    - No other patch went stale.
  - **Not a test-first change:** a removal has no failing test. The
    witness is that nothing outside the file referenced the symbols, and
    that the surviving paths keep their tests.
  - D39 was unanswered at the time of this entry. It was decided later on
    2026-12-20; see the D39 block in the S3 design entry.
  - **Adversary review of S3f: merge.** Behaviour is unchanged for every
    case without an authenticated dispatcher (unknown shard, shard
    without aux, panic mapping, metrics, V2). Nothing else in the
    workspace referenced the removed symbols. ADR-025's 2026-12-20
    amendment already names `ForwardAuditEvent` as the replacement. All
    173 mutant patches apply.
    - Nit, left as is: `TestClient`'s leaf DER is now unused (`_leaf`).
    - Nit, checked: the V2 no-aux ParseError case is still pinned, by
      `unknown_tag_without_aux_is_parse_error`.
    - Pre-existing: ADR-041 keys the per-peer cap on the certificate
      fingerprint, while the code keys it on peer IP. Escalated as
      `specs/escalations/2026-12-20-adr-041-per-peer-cap-keyed-on-cert-code-keys-on-ip.md`.
- **D38b S3f merged (#468, 2026-12-20).**
- **Kernel-coverage gate fix (2026-12-20, branch
  `parity/kernel-coverage-module-use`):** resolves
  `specs/escalations/2026-12-20-kernel-coverage-counts-a-module-use-as-a-live-wrapper.md`.
  - A module-level `use` is no longer a live caller. An `as` alias is
    chased to its callers.
  - `ANY_FN` now parses `pub(crate)`, `pub(super)` and `pub(in …)`
    functions. Before, their bodies were credited to the preceding scope.
  - **Re-measured:** depth 1 is unchanged at **136/155** (19 orphaned, 19
    allowlisted). Wrapper-only went from **8 to 9**
    (`can_remove_device_state`); test-only went from **28 to 30**
    (`shard_code_accepts_writes`, `is_consumer_stalled`). These are the
    escalation's predicted drop, shown in depth 2 because each kernel is
    also called by name in its file.
  - New `--self-test` (9 synthetic verdicts) runs in `make kernel-coverage`
    and in the CI job of the same name, which keeps its name for ruleset
    `main-2`. Both fixes failed the self-test before they landed.
  - Figures were updated in `CLAUDE.md`, `specs/fidelity/INDEX.md` (which
    was stale at 127/152 from 2026-12-18) and
    `docs/architecture/formal-verification.md` (stale at 119/145).
  - The three kernels newly marked wrapper-only or test-only are rules
    that were credited as shipped. Each is owed a production caller or an
    explicit UNBUILT mark.
  - **Adversary review of the gate fix: merge with follow-ups.** All fixed
    on the same branch.
    - F1: a `use` is now never a caller wherever it stands. The first fix
      held only before a file's first `fn`, and the records overstated
      it.
    - F2: aliases are chased on continuation lines and after the first fn.
    - F3: the alias cycle guard. A self-alias had crashed the gate.
    - F4: alias scope follows visibility (file, crate, repository).
    - F5: the self-test has 9 → 16 verdicts, and nine gate mutants are
      killed.
    - Workspace verdicts are unchanged: 136/155, 9 wrapper-only, 30
      test-only.
    - Still unpinned: dropping the exclusions in the recursive alias
      call.
    - Recorded as a known weakness: `spawn` and `handle` name collisions
      decide two kernels' depth-2 liveness.
- **Kernel-coverage fix merged (#469, 2026-12-20).**
- **The three kernels it exposed (2026-12-20, branch
  `parity/unshipped-kernels`):**
  - `can_remove_device_state` (I-D5): already marked UNBUILT in
    `enforcement-map.md`. The gate now agrees. No change.
  - `is_consumer_stalled` (cited in the I-L4 row): stall detection is not
    on the enforced GC path. The map row now says so.
  - `shard_code_accepts_writes` (I-O6, Π) exposed two gaps.
    - **Latent:** `OpenRaftLogStore::precheck_append` and `submit_intents`
      checked only the W4 maintenance flag. A merge source moved to
      `Retiring` by `RaftShardStore::merge_shards` would go on accepting
      writes and intents.
      - The failing test showed `Ok(SequenceNumber(4))`.
      - It is latent, not live. The only production path to `Retiring` is
        admin `MergeShards`, which refuses unconditionally while
        `MERGE_COPY_AND_RETIRE_WIRED` is `false` (`storage_admin.rs`,
        #338).
    - **Live, found by the review (F2a):** `put_intent_and_fan`, the
      decoupled-ack path the gateway acknowledges PUTs on, checked no shard
      state at all. A PUT to a shard in maintenance was stored, fanned and
      **acknowledged**, contrary to I-O6. The failing test showed `Ok(())`.
    - **Fix:**
      - `ShardState::admit_write`: the kernel decides, and a `match` picks
        the error.
      - `ShardSmInner::effective_state`: maintenance overrides the
        lifecycle state.
      - `OpenRaftLogStore::admit_write`.
      - Every write entry point calls them: `precheck_append` (all append
        variants), `submit_intents`, `put_intent_and_fan` (after the
        durability guard, before anything is stored), plus the in-memory
        and legacy stores and `shard_health`.
    - **Tests:**
      - `write_admission_follows_the_lifecycle_state`;
      - `put_intent_and_fan_refuses_a_shard_in_maintenance`;
      - `admit_write_refuses_with_the_state_s_error` (every arm's error).
    - **Mutants**, all killed: `IO6-admit-write-kernel`,
      `-effective-state-maintenance`, `-precheck-admits`,
      `-intents-admit`, `-memstore-admit`, `-legacy-raft-admit`,
      `-decoupled-ack-admit`, `-election-error`, `-quorum-lost-error`.
    - **Adversary review: merge with follow-ups.**
      - F1 (the Retiring gap called live) and F3 (the I-O6 row omitted the
        decoupled-ack path) are corrected in these records and the map.
      - F2a is fixed. The Election-arm mutant is killed.
      - F6 and F7: no regression from the Election and QuorumLost arms
        (production never writes those states) or at split cutover.
    - **Owed (F2b):** admission is advisory. The apply side of
      `AppendDelta`, `ChunkAndDelta` and `IncorporateIntents` does not
      re-check state, so a write prechecked before a state change commits
      after it. The forwarding paths precheck a follower's possibly lagging
      view.
    - **Preconditions for setting `MERGE_COPY_AND_RETIRE_WIRED`** (#338),
      recorded so the merge cannot be enabled without them:
      - (i) an apply-time admission check, or drain-before-retire (F2b);
      - (ii) intents acknowledged on a source before it retires must be
        re-routed to the merged target or drained first. Otherwise
        `drain_tick` retries `submit_intents` on the retiring shard for
        ever, and the acknowledged write is never incorporated (F4,
        I-L16);
      - (iii) a refusal for `Retiring` that makes clients re-route.
        `MaintenanceMode` is retriable and the gateway retries the dead
        shard; split uses `KeyOutOfRange` for this (F5). Architect default:
        `KeyOutOfRange` when the merge lands.
  - Kernel coverage: test-only went from 30 to **29**; depth 1 is
    unchanged at 136/155.
  - Lemma gate: I-O6 is Π, so no safety-lemma verdict moves.
- **#470 merged (2026-12-20).**
- **I-O6 at apply time (2026-12-20, branch `parity/io6-apply-time`):**
  closes #470's review F2b for the production store.
  - `ShardSmInner::write_refusal` is checked at the top of the
    `AppendDelta`, `ChunkAndDelta` and `IncorporateIntents` apply arms,
    before any mutation, including chunk refcounts. When the effective
    state (maintenance over lifecycle) does not admit writes, through the
    kernel, it returns the new `LogResponse::Refused(state_code)`.
  - The state is replicated, so the refusal is deterministic on every
    replica. A write prechecked before `SetMaintenance` or
    `SetShardState(Retiring)` that commits after it is refused, not
    appended. It still consumes a log index.
  - `LogResponse::appended(shard_id)` maps `Refused` to the state's
    admission error, so callers see `MaintenanceMode` rather than
    `Unavailable`. The six append-result matches in
    `OpenRaftLogStore` and `submit_intents` use it.
  - Test: `write_commands_are_refused_at_apply_when_the_shard_does_not_admit`.
    It covers maintenance and Retiring for all three commands, nothing
    appended, Splitting admitted, and the error mapping. It failed first
    (no variant).
  - Mutants `IO6-apply-append`, `-apply-chunk-and-delta`,
    `-apply-incorporate` and `-refused-maps-to-unavailable`: all killed.
  - **Not covered:**
    - the legacy `raft_store.rs` state machine, which is not the
      production store;
    - a multi-node race test: the unit test drives apply directly;
    - `LogResponse` gains a variant, so a rolling upgrade across this
      change would fail to decode it. There are no production installs.
  - Precondition (i) for enabling merge (#338) is met for the log.
    Preconditions (ii) (stranded acknowledged intents) and (iii) (a re-route
    error for Retiring) remain.
  - **Adversary review: merge with follow-ups.** Determinism holds:
    `state` and `maintenance` change only through the log, and snapshot
    install restores both. The guard comes before every mutation, and no
    production flow commits a write in a non-admitting state. Follow-ups
    on the same branch:
    - **F3:** the singular `IncorporateIntent` arm was unguarded. It has no
      production producer, but an old log could replay one. It is now
      guarded, the doc comment is corrected, and mutant
      `IO6-apply-incorporate-one` is killed.
    - **F6:** two survivors: the guard moved below the refcount update in
      `AppendDelta` and in `ChunkAndDelta`. The test now carries chunks,
      seeds chunk 1 before the shard stops admitting, and asserts
      refcounts and chunk metadata are unchanged. Mutants
      `IO6-apply-append-after-refs` and `-chunk-and-delta-after-refs` are
      killed. The first survived until the seed was added: a reference to
      an absent chunk left the state empty.
    - **F7 (records):** "a write that raced a state change is refused on
      every replica" holds for log writes only. `put_intent_and_fan`
      checks once, then acknowledges on the intent quorum. A PUT racing
      `SetMaintenance` or `SetShardState(Retiring)` is acknowledged, and
      its intent is refused at apply: delayed under maintenance, stranded
      under Retiring. The map's I-O6 and I-L16 rows now say so. Closing it
      needs the decoupled-ack path to re-check admission after the fan
      (it still cannot un-ack), or the state change to wait for the shard's
      acked backlog. That is folded into merge precondition (ii).
    - Low, pre-existing: a snapshot from before #373 has no topology
      section, so the installing replica keeps its old `state`.
- **One tenant-SAN parser (#442 S2 review F4; I-NG21, I-Auth3), 2026-12-20.**
  Before this change there were two tenant parsers:
  - The native gateway compared bytes: any canonical
    `spiffe://kiseki/tenant/<x>` passed, whatever `x` was.
  - `tenant_identity` took five spellings of one UUID.

  Found on reading: `enforce_san_payload_tenant_match` waves the tenant
  `dev` through as the plaintext principal. A TLS certificate carrying
  `spiffe://kiseki/tenant/dev` therefore skipped the cross-tenant check.
  Issuing that certificate needs the cluster CA, so this was a
  defence-in-depth hole, not an open door.
  - `tenant_identity` now accepts only the canonical spelling
    (`canonical_org_id`).
  - `extract_canonical_tenant_san`, which both gateway listeners use,
    requires `tenant_identity` to accept the certificate after the byte
    check. New error `NotATenantIdentity`, reason tag
    `NOT_A_TENANT_IDENTITY`.
  - Tests: `a_san_that_names_no_org_id_is_not_a_tenant` covers `dev`, a
    non-UUID id, upper case, a cluster URI and an admin OU.
    `only_one_canonical_tenant_san_names_a_tenant` now covers the four
    alternative spellings and `dev`. Both failed before the fix.
  - Mutants `F4-tenant-san-canonical-spelling` and
    `F4-gateway-defers-to-tenant-identity` are killed.
  - The acceptance steps mint lower-case UUID SANs. The feature text's
    `spiffe://kiseki/tenant/org-pharma` is a label that the steps replace
    with a UUID.
  - Not done: the SigV4 and NFS-over-TLS attribution paths (I-Auth5).
  - **Adversary review: block until F1.**
    - **F1, High.** `mint_client_cert_with_serial` put
      `spiffe://cluster/client/<cn>` beside the tenant URI. My claim that
      "the steps already mint UUID SANs" missed it. Such a certificate
      names no tenant, so the unrevoked step of the CRL scenario failed on
      the native TCP-framed listener. The data-path gRPC step goes through
      the same interceptor.
      - Executed, not inferred: with the old fixture the scenario failed
        one step; with the fixed fixture (the tenant URI alone) it passes,
        14/14.
      - No production code checks `spiffe://cluster/client`.
    - **F2.** The map note had broken the auth table. It is moved below
      the table.
    - **F4.** I-NG21 said "non-kiseki SAN URIs are ignored", but the code
      refuses a cluster URI beside the tenant URI (D26a). I-NG21 is now
      amended: a cluster URI is kiseki's own, an administrative OU names no
      tenant, and the org id has one canonical spelling.
    - **Gap closed:** the gateway test now pins that an `OU=tenant-admin`
      certificate passes (I-Auth6).
    - Confirmed sound: `.map(|_| canonical)` needs no id comparison (both
      parsers read the same single URI). The `dev` bypass is reachable
      only through the plaintext principal (`require_tls = cfg.tls.is_some()`).
      No survivors.
    - Pre-existing, not fixed: the TCP-framed refusal emits no audit
      event, while the gRPC path does. The I-Auth4 map row's "no
      management-network bind" may be stale against `83f50eca`.
- **I-NG7: the framed listener records its certificate refusals (#472
  review, pre-existing finding), 2026-12-20.** The gRPC interceptor
  recorded a refused certificate in the cluster audit log. The framed-TCP
  listener closed the session and wrote only a debug log.
  - `principal_from_leaf` now decides and emits the interceptor's reason
    tag with the peer address. Its missing-certificate branch
    (`CLIENT_CERT_MISSING`) is defensive and unreachable under TLS: the
    verifier makes client authentication mandatory, so the handshake fails
    first.
  - `TcpFramedListener::with_audit_sink` carries the sink. The runtime
    passes the interceptor's `AuditLogSink`; the default is
    `NullAuditSink`.
  - Test `a_refused_certificate_is_audited_with_the_grpc_reason_tag`
    failed first. Mutant `ING7-framed-refusal-audited` is killed.
  - Not tested: the runtime wiring itself. A dropped `with_audit_sink`
    would survive every test, because no scenario drives a refused
    certificate into the cluster audit log on either native listener.
  - I-NG7 stays UNBUILT: accepted data-plane operations are unrecorded.
  - **Adversary review: merge with follow-ups.**
    - No new flood vector. The emit is reached only after a completed mTLS
      handshake, CRL included.
    - **Fixed: the actor.** The gRPC path writes actor `unidentified`,
      while the framed path wrote a bare IP. The new trait method
      `AuditSink::emit_security_failure_at(reason, listener, peer_addr)`
      keeps the actor `unidentified` and puts the listener and address in
      the description. The old description ("at the SAN interceptor") was
      also wrong for the framed listener.
      - Test: `a_framed_refusal_keeps_the_address_out_of_the_actor`.
      - Mutants: `ING7-framed-actor-is-not-the-address` (new) and
        `ING7-framed-refusal-audited` (regenerated), both killed.
    - **Fixed: the records.** The `CLIENT_CERT_MISSING` sentence above is
      corrected, and the map row's stale 2026-12-19 sentence is marked.
    - **Owed:**
      - Rate-limit or coalesce SAN refusals on both listeners. A holder
        of a CA-issued certificate that names no tenant gets one record
        per handshake on the framed listener and one per RPC on gRPC,
        into an unbounded in-memory `AuditLog`.
      - Handshake refusals, such as a revoked certificate, are recorded
        nowhere. Recording them needs that rate limit first. Whether
        I-NG7 covers them, since they come before any operation, is an
        architect call.
      - A per-peer cap rejection is only logged.
- **ADR-041 per-peer cap keyed on the certificate (escalation
  2026-12-20-adr-041-…, now Resolved), 2026-12-20.**
  - The code is brought to the ADR, fix (b). Under mTLS the cap is
    charged after the handshake, keyed on the SHA-256 fingerprint of the
    peer leaf. Plaintext keeps the address. The loopback exemption is
    unchanged.
  - Test `the_per_peer_cap_counts_certificates_not_addresses` covers
    three cases: a second certificate from the same address is served,
    one certificate cannot exceed the cap, and closing a connection frees
    its slot. It failed first under address keying.
  - Mutants `ADR041-cap-keyed-on-cert`, `-cap-limit-inclusive` and
    `-cap-slot-released` are killed. `kiseki-raft` gains `aws-lc-rs`,
    already the workspace's crypto crate.
  - **Owed (architect):** the outbound pool (256) plus the aux mux (4)
    exceeds the inbound cap (256). ADR-041's test row uses 16.
  - **Owed (from #473):** rate-limit SAN refusal records on both native
    listeners.
  - **Owed (spec gap, analyst):** D32b's per-origin forward limit has no
    invariant. A token-bucket kernel needs one first: a Π obligation,
    which moves the lemma-index counts. It is deferred while the handler
    it guards stays unmounted (step 2d, blocked on D39a).
  - **Adversary review: merge with follow-ups.** The certificate keying,
    the RAII slot and the test are correct.
    - **F1, High, fixed in this PR.** Removing the per-IP cap before the
      handshake made a pre-existing hole reachable from one host. There
      was no handshake timeout, so idle sockets held an fd each until
      `accept` hit EMFILE, and `run` then exited for good (nothing
      restarts it).
      - Fix: `RAFT_HANDSHAKE_TIMEOUT` = 10 s (test
        `a_stalled_handshake_is_closed`, mutant
        `ADR041-handshake-timeout`), and an `accept` error now backs off
        and continues. The backoff is untested.
    - **F2, fixed.** The escalation had said ADR-041 accepted the
      handshake-flood cost. It did not weigh it. Corrected.
    - **F8, fixed.** The plaintext cap and the production loopback default
      were untested. Now covered by test
      `the_plaintext_cap_counts_addresses_and_loopback_is_exempt_by_default`,
      with mutants `ADR041-plaintext-cap` and
      `ADR041-loopback-exempt-default`.
    - **F7, corrected.** The true outbound figure also counts one
      connection per group replicating to the peer. The pool docstring's
      stale "Default `16`" is fixed.
    - **Pre-existing, recorded, not fixed:**
      - The `active_connections` gauge is set only on admission, so it
        reads stale-high.
      - The cap-exceeded metric label is now a fingerprint, not an IP.
      - Certificate rotation lets a node hold up to 2× the cap until old
        connections close.
      - A v4-mapped `::ffff:127.0.0.1` peer is not `is_loopback()`.
      - The loopback exemption could be narrowed to plaintext only.
- **Legacy `RaftLogStore` removed (#471 follow-up, "the legacy apply is
  not covered"), 2026-12-20.**
  - `kiseki-log/src/raft_store.rs` held an in-memory command-log store
    with its own apply. Its only reference outside the file was a
    `lib.rs` re-export, and its apply had drifted from the production
    state machine (no I-O6 refusal at apply). Removed rather than
    patched.
  - The file keeps `LogCommand` and its payload types, plus the postcard
    wire-stability tests. The three tests that drove the store went with
    it: `kiseki-log` drops from 299 tests to 296. The workspace builds.
  - Mutant `IO6-legacy-raft-admit` targeted the removed store and is
    deleted.
  - Checked against those tests' append-only rule: #471's
    `LogResponse::Refused` is the last variant, so the existing indices
    are unchanged.
  - The map's I-O6 row is corrected. It had misnamed the store
    `RaftShardStore`.
  - **Process note:** #474's branch was created from a stale local
    `origin/main` (no `git fetch`) and conflicted with #473 in this file.
    It was merged and re-verified (`make` rc=0). Fetch before branching.
- **D38b S3c built (2026-12-20, branch `parity/audit-forward-s3c`):** the
  store side of audit forwarding, under the owner's D39d and D39e. Nothing
  in production builds `OpenRaftAuditStore` until step 2d, so none of this
  runs in a deployed node yet.
  - **Lemma and units:** I-A1 (each forwarded record committed once) and
    I-A2/I-A3 (what a tenant sees). No kernel or bridge moved, so `make
    verify-lean` was not run.
  - **`AuditCommand::AppendEventFrom.origin_node` is the FQDN (D39e).** It
    was a `u64` Raft id. It changed in place, not as a new variant: no audit
    Raft group has run in production, so no persisted log holds the old
    form. The idempotency window keys on the FQDN, so two nodes that share
    a Raft id but not a name are different origins.
  - **`AuditEvent.origin_node: Option<String>`**, `#[serde(default,
    skip_serializing_if)]`.
    - Only the state machine sets it, from the command. `append_from`
      ignores any value on the caller's event (test and mutant
      `S3c-store-origin-from-caller`).
    - `tenant_export` clears it (D39d).
    - The cluster-admin JSON and the CLI table show it (D32c), with `-`
      for a local record. That endpoint is cluster-admin only (I-A3).
    - 32 existing struct literals gained `origin_node: None`.
  - **`ORIGIN_WINDOW` is 32 768**, `pub`, with a `const` assertion that it
    covers 1000/s × 15 s + 2000 = 17 000 (the S3 design's defect). The
    assertion is the test: a smaller window does not compile. A runtime
    test of the same constant fails clippy's `assertions_on_constants`.
  - **`AuditResponse::Duplicate`**, appended last, so postcard indices are
    unchanged. A retry now reports `Duplicate` rather than `Ok`.
  - **`OpenRaftAuditStore`** gains `current_leader`, `voters` (learners
    excluded) and `append_from`. `append_from` returns `AppendedFrom`
    (`Applied`/`Duplicate`) or `AppendFromError` (`NotLeader(hint)`/
    `Unavailable`).
  - **`impl AuditForwardSink for OpenRaftAuditStore`** in
    `kiseki-server/src/audit_forward.rs`, keyed on `ForwardOrigin.fabric_id`.
  - **Tests, each failing first:**
    - `the_origin_fqdn_keys_the_window_and_is_recorded_but_not_exported`;
    - `append_from_commits_once_per_origin_and_records_the_fqdn` (a real
      single-node group, with a learner);
    - `the_raft_sink_keys_on_the_fqdn`;
    - `the_admin_audit_json_shows_the_origin_node`;
    - `the_audit_table_shows_the_origin_node`.
  - **Mutants, all killed:** `S3c-apply-records-origin`,
    `-export-omits-origin`, `-duplicate-response`, `-window-keyed-on-fqdn`,
    `-voters-exclude-learners` (survived until the learner was added),
    `-store-origin-from-caller`, `-sink-keys-on-fqdn`, `-admin-json-origin`,
    `-cli-origin-column`. Four older patches went stale on the inserted
    field and were regenerated: `D29a-ii-downgrade`, `D29a-origin-dedupe`,
    `D38b-S3d-description-kept`, `D38b-S3d-origin-from-san`.
  - **Adversary review: merge with follow-ups.** It found no path by which
    a caller-supplied value reaches `origin_node` or the idempotency key on
    the Raft path, and no live route by which a tenant sees the field.
    - **F1, resolved by merging `main`:** the branch predated #476, which
      records D39.
    - **F2, fixed:** the non-Raft stores (`AuditLog`, the one production
      uses, and `RaftAuditStore`, which `PersistentAuditStore` wraps) kept a
      caller's `origin_node`, and their tenant exports returned it. Both
      `append`s now clear it. Test
      `a_non_raft_store_drops_a_callers_origin_node`; mutants
      `S3c-auditlog-drops-origin`, `S3c-raftstore-drops-origin`.
    - **F8, fixed:** the store's error mapping was untested. It is now
      `map_append_error`, tested on constructed openraft errors
      (`append_errors_map_to_not_leader_only_on_forward_to_leader`; mutant
      `S3c-not-leader-mapping`). Still untested: a snapshot install that
      carries `origin_node`, and `stamp_if_zero` inside `append_from`.
    - **F3, owed to the S3e/2d design (architect):** a node re-imaged under
      the same FQDN restarts its `origin_seq` at epoch 1, counter 0. The
      leader's window still holds the old incarnation's values, so new
      records answer `Duplicate`, which the forwarder takes as done: lost
      records (I-A1). Keying on the Raft id had the same hazard on id reuse.
      The key needs a per-incarnation part, or the window must reset on a
      membership change. Moving a peer from IP to FQDN (D39c) likewise
      changes the key while retries are in flight.
    - **F4, recorded:** per-origin windows are never pruned. At 32 768
      13-digit values, a JSON snapshot carries about 460 KB per origin
      ever bound. Only bound voters create keys.
    - **F5, recorded:** the key is canonical only because the handler's
      `is_node_name` refuses upper case and a trailing dot.
      `OpenRaftAuditStore::append_from` is `pub` and does not check.
      `is_node_name` also accepts a single-label name, so "FQDN" is not
      enforced as fully qualified.
    - **F6, pre-existing:** the admin fan-out merges peers' JSON
      (`fetch_peer_audit`, plain HTTP with a bearer token) after only the
      tenant-scope check. A peer's `origin_node` is as trustworthy as its
      other fields, which is to say not authenticated at the receiver.
    - **F7, owed:** the dashboard's audit table (`fragment_audit_table`)
      has no origin column. D32c is met in the JSON and the CLI only.
  - **Not done here:** S3b (startup verdicts, with the GCP FQDN move under
    D39c), S3e's forwarder against the real store, and 2d.
- **D38b S3b built (2026-12-20, branch `parity/audit-forward-s3b`, stacked
  on S3c):** startup verdicts on the Raft peer list and on this node's own
  certificate, under D32a and the owner's D39c.
  - **Lemma and units:** I-Auth1 (a fabric identity binds to exactly one
    voter). The counting decision is unit 21's `fabric_binding_admitted`,
    unchanged. The verdicts are tested Rust, not mechanized. No kernel or
    bridge moved, so `make verify-lean` was not run.
  - **`config::parse_raft_peers`:** a `KISEKI_RAFT_PEERS` entry without
    `=`, or with a non-`u64` id, stops the node. It used to be dropped
    silently, shrinking the voter set (S3a review F3). Entries are trimmed.
  - **`fabric_binding::raft_peer_verdict`**, run in `run_main` straight
    after `install_raft_tls`, before any Raft group joins:
    - in every profile, a repeated Raft id or a host that is neither a node
      name nor a canonical IPv4 literal is refused;
    - with more than one voter, an IP host (IPv4 or bracketed IPv6) and one
      host listed under two ids (case and one trailing dot folded) are
      refused under production and logged as warnings under dev and test;
    - a single voter is never refused for its address.
  - **`fabric_binding::own_binding_verdict`:** with TLS configured and more
    than one voter, the node's certificate must carry a unique fabric id
    that binds to its own Raft id. Production refuses otherwise; dev and
    test warn. Without TLS there is nothing to check.
  - **D39c, same change:** `infra/gcp/perf-cluster.tf` lists the voters by
    their GCE zonal DNS names
    (`kiseki-storage-N.<zone>.c.<project>.internal`), not `10.0.0.x`. The
    perf cluster sets no `KISEKI_PROFILE`, so it runs production and would
    otherwise have stopped. The seed wait in `setup-raw-storage.sh` now
    reads `SEED_HOST`. **Not run against GCP:** that the zonal names
    resolve on the VMs (the project needs zonal internal DNS) is unchecked.
    `terraform fmt -check` passes.
  - **Scenario changed:** "A node whose deployment profile differs from
    its cluster's stops" now restarts node-3 with `KISEKI_PROFILE=dev`, not
    `production`. Under production the node stops before joining, on the
    loopback peer list (S3b) or on mlock (D26c-i), so the scenario no longer
    witnessed the profile rule. Dev is the weaker profile in a test
    cluster, the case the rule guards. A new step, "node-3's output names
    the cluster profile rule", reads the restarted node's captured output
    (review F4). Run: 1 scenario, 7 steps passed. Falsified: restarting with
    `production` again fails that step, and the captured output shows the
    node stopped on S3b's IP refusal. So before this change the scenario
    could pass without the profile rule firing.
  - **Tests, each failing first:**
    - `a_repeated_id_or_bad_host_is_refused_in_every_profile`;
    - `production_refuses_ip_and_shared_hosts_and_dev_warns`;
    - `the_node_certificate_must_bind_to_its_own_id`;
    - `a_malformed_raft_peer_entry_is_an_error`;
    - `startup_refuses_a_certificate_bound_to_another_voter_in_production`
      (reads a minted certificate from disk).
  - **Mutants, all killed by tests:** `S3b-repeated-id`,
    `-bad-host-refused`, `-single-voter-exempt`, `-ip-host-flagged`,
    `-shared-host-flagged`, `-dev-warns`, `-own-binds-self`,
    `-own-missing-fabric-id`, `-config-malformed-refused`,
    `-runtime-reads-own-cert`.
  - **Adversary review: merge with follow-ups.** No spelling it tried
    (case, trailing dots, IPv4-mapped and scoped IPv6, empty hosts, ports,
    `+1` ids) lets one certificate bind to two voters or a production node
    start with an unbindable list.
    - **F1, fixed:** the shipped examples (`examples/cluster-*.env.node*`)
      and `docs/api/environment.md` listed voters by IP and set no profile,
      so they now refused to start. The docs' `fabric/1` certificate would
      also refuse, since an all-digit id is not a node name. Examples and
      docs now use `nodeN.kiseki.example`, and say the fabric id is the
      node's host as `KISEKI_RAFT_PEERS` lists it.
      `docs/admin/configuration.md` no longer says malformed entries are
      skipped.
    - **F2, fixed:** no test covered the wiring. Removing the call in
      `run_main`, passing `false` for production, or turning the config
      panic into `unwrap_or_default` (a silent single-node start) all
      survived. New integration test
      `crates/kiseki-server/tests/startup_peer_refusal.rs` spawns the
      binary and checks the refusal message, not only the exit. Mutants
      `S3b-runtime-call-present`, `-runtime-call-production` and
      `-config-panics-on-malformed` are killed. The first version matched
      `D32a` alone, which the dev warning also prints, so the production
      mutant survived. It now also requires "refused under the production
      profile".
    - **F3, fixed:** `perf-suite.sh` picked the "other" storage node by
      removing `LEADER_HOST` from a list of IPs. With an FQDN leader it
      removed nothing and could measure leader to leader. `perf-common.sh`
      now sets `LEADER_IP` with `getent ahostsv4`, which passes an IP
      through, and the filter uses it.
    - **F4, fixed:** see the scenario note above.
    - **F5, owed to 2d:** the self-binding check uses this node's own peer
      list. Nothing checks that the list matches the leader's, so S3d
      review F7(a)'s "S3b enforces this" holds only in production, with
      TLS and identical lists.
    - **F6, recorded:** the GCP cluster is unverified. A domain-scoped
      project id (`example.com:proj`) would put a `:` in the host, which is
      refused in every profile. Pre-existing: `setup-raw-storage.sh`
      configures no keyserver or dev key, so under production `/health`
      answers 503 and the seed wait never succeeds. The perf cluster does
      not serve under production with or without this change.
    - **F7, pre-existing (S3a):** `localhost` and single-label names pass
      as identities in production. The binding stays unique; whether D32a
      wants fully qualified names is open.
    - **F8, recorded:** `main.rs` binds the advisory listener before
      `run_main`, so one listener is up briefly before a refusal. No Raft
      group exists yet. `KISEKI_MGMT_PEERS` is strict but untrimmed, and
      `KISEKI_FABRIC_PEERS` and `KISEKI_RAFT_ADDR` still drop malformed
      values (pre-existing).
  - **Not done here:** voters added later through Raft membership
    (`add_voter`) are not checked against these rules (S3a review F3's
    second half; owed to S3e/2d, where the handler reads membership).
  - **CI flake in S3c's test, fixed here:** on #478's first run,
    `append_from_commits_once_per_origin_and_records_the_fqdn` (merged in
    #477) panicked when `add_learner` answered `InProgress`. The initial
    membership entry was not yet applied, and openraft refuses a membership
    change until the previous one commits. The test now waits for the
    applied index to reach the membership log id first. It passed 8 of 8
    local runs, but it passed locally before the fix too, so the race is
    reasoned closed, not reproduced.
- **S3c review F3 closed (2026-12-21, branch
  `parity/audit-origin-incarnation`, PR #479):** a restarted, re-imaged,
  restored or cloned node's forwarded records are no longer answered
  `Duplicate`.
  - **Lemma:** I-A1 (every audit event committed once, none lost). No
    kernel or bridge moved, so `make verify-lean` was not run.
  - **Defect:** `OriginSequence` numbered the boots of one data directory
    with a persisted epoch. A node re-imaged under the same FQDN started at
    epoch 1 and reissued its old install's `origin_seq` values. The leader's
    window, keyed by FQDN since D39e, still held them and answered
    `Duplicate`. The forwarder took that as committed, so the records were
    lost.
  - **Three designs, two rejected by adversary review:**
    1. A clock-floored epoch, `max(previous + 1, minutes since 2026)`.
       Rejected: a far-future boot leaves huge values that evict every
       correct one; a recent crash loop runs the epoch ahead of the clock
       and a re-image soon after reissues it; a pre-2026 clock reproduces
       the defect exactly.
    2. A random incarnation persisted once per data directory. Rejected on
       the second review: a lost epoch file, a restored backup or a cloned
       image still reissues keys under the same incarnation (probe: delete
       the epoch file and the next open reissues `seq 1099511627776`).
    3. **Adopted, architect default:** a random, non-zero incarnation taken
       fresh at **every server start**, with `origin_seq` counting from 1
       under it, and **nothing persisted**. The key is `(origin FQDN,
       incarnation, origin_seq)`.
  - **Why nothing needs persisting:** a key only has to survive the retries
    of the action that issued it. The forwarder retries in-process, within
    its own deadline, and has no durable queue (none in the tree). Every
    persisted design reopened the collision in some way that state can be
    lost or copied. **A durable forward queue would invalidate this:** a
    queued record would outlive its incarnation. The `origin.rs` module doc
    and the ADR-025 amendment both say so.
  - **Rule:**
    - The leader keeps one window per incarnation, at most
      `MAX_INCARNATIONS` = 4 per FQDN, evicting the oldest first-seen, so a
      voter cannot grow the leader's memory by rotating incarnations. An
      evicted window belongs to a boot replaced several times since, whose
      retries have stopped; a straggler would apply again, a duplicate and
      never a loss.
    - The counter saturates: after `u64::MAX - 1` it hands out nothing
      rather than wrapping onto issued numbers.
    - **Wire:** `ForwardAuditEventRequest.origin_incarnation` (`fixed64`,
      field 7). The handler refuses 0, proto3's unset value, during
      validation and before the rate limiter.
      `AuditCommand::AppendEventFrom` gains the field in place: no audit
      Raft group has run in production (checked by the review: the store,
      `with_audit_forward` and `AuditForwarder::new` have test callers only).
      ADR-025's `ForwardAuditEvent` amendment is extended, not replaced.
    - **Trust:** the incarnation is self-declared by a bound voter. It can
      only scope, or defeat, that voter's own deduplication.
  - **Removed:** the `audit-origin-epoch` file, the epoch bit layout and
    `epoch_of`. This also retires the earlier review's F5 (two processes
    sharing a data directory issued identical numbers) and F6 (an epoch file
    holding `u64::MAX` panicked).
  - **Second review, other findings:**
    - Fixed: two-part-key wording in the proto, the handler, the store,
      `raft_store.rs` and `types.rs`; the snapshot comment, which claimed
      old snapshots still parse. A snapshot in the pre-incarnation shape is
      refused as InvalidData, not misread, and none exists.
    - Fixed: no test showed that validation precedes the limiter. The
      malformed-request test now asserts that no bucket was created.
    - Recorded: a rolling upgrade from a build without field 7 fails the old
      followers' audited actions (they send 0) until upgraded. That is
      acceptable with no production deployment.
    - Recorded: snapshots grow to about 1.8 MB per FQDN when every window is
      full, and departed FQDNs are never pruned (S3c review F4, owed).
    - Recorded: `append_from` and `apply_command` accept incarnation 0, and
      the leader's local path bypasses the handler. Unreachable, since
      `OriginSequence` never yields 0.
    - Still open: a node whose identity moves from IP to FQDN (D39c) gets a
      new window key; with per-boot incarnations that move needs a restart,
      which already starts a new window.
  - **Tests, failing first:** `every_boot_is_a_fresh_nonzero_incarnation`,
    `a_boot_hands_out_distinct_numbers_from_one`,
    `an_exhausted_boot_hands_out_nothing` (now also checks no wrap),
    `a_reimaged_origin_has_its_own_window`,
    `incarnations_per_origin_are_capped_oldest_first`. Extended: the store
    and adapter tests apply a second incarnation of the same FQDN; the
    handler refuses an unset incarnation and spends no token on any
    malformed request; the handler and both forwarder paths are checked to
    carry the incarnation; the mTLS end-to-end test sends a full 64-bit
    value over the wire.
  - **Mutants, all killed:** `F3-incarnation-per-boot`,
    `-incarnation-nonzero`, `-sequence-saturates`, `-sequence-from-one`,
    `-window-per-incarnation`, `-incarnation-cap-oldest`,
    `-incarnation-cap-bound`, `-store-carries-incarnation` (survived until
    the store test used a second incarnation), `-handler-refuses-unset`,
    `-handler-passes-incarnation`, `-forwarder-sends-incarnation`,
    `-adapter-passes-incarnation`, `-validate-before-limiter`. Removed with
    the persistence they tested: `D29a-origin-epoch-persist` and
    `D29a-origin-epoch-reset`. Nine older patches went stale on the new
    parameter and were regenerated.
  - **Flake fixed in passing:**
    `nothing_committed_by_the_deadline_is_unavailable` timed its 150 ms
    overrun margin from before building the forwarder, whose setup fsynced
    the origin files then. It now times from the commit.
- **D38b S3e completed: the forwarder against the real store (2026-12-21,
  branch `parity/audit-forward-real-group`):** the crate-level 3-node mTLS
  test S3e owed.
  - **Lemma:** I-A1. No kernel or bridge moved, so `make verify-lean` was
    not run.
  - **Test:** `forwarding_commits_once_through_a_real_three_node_audit_group`
    (`audit_forward.rs`, `transport_tests`, Linux only).
    - Setup: three `OpenRaftAuditStore` replicas in one Raft group, on
      voters `127.0.0.{1,2,3}`. These are distinct loopback hosts, so each
      fabric certificate binds to exactly one voter; that also answers
      S3d review F1 for tests. Each node serves `ForwardAuditEvent` over
      mTLS. The handlers run as dev, since IP identities are admitted only
      outside production (D32a).
    - It drives three writes: a follower's `AuditForwarder`, the leader's
      own (local path), and a raw retry of one key over the wire.
    - It requires all three replicas to converge on exactly three records,
      each credited to its origin's address and HLC node id. The two
      forwarded records' origin is the authenticated certificate; the
      leader-local record's is the forwarder's configured `ForwardOrigin`.
    - It passed five runs in a row, in 0.2–3.2 s.
  - **Defect found by the test, fixed:** the two paths stored different
    records for one event.
    - The leader stamps a forwarded record's HLC node id with the bound
      origin (handler step 5). The forwarder's local path kept the
      caller's node id. So the stored record depended on which node
      happened to lead.
    - `AuditForwarder::commit` now stamps the origin's Raft id before
      either path. This is consistency, not a security fix: the local caller
      is the node itself. It does change stored values: two production
      emitters write `NodeId(0)` (`lease_event` in the native gateway,
      `audit_event` in the key manager), and their records now carry the
      node's Raft id. No production code reads an audit event's HLC node id
      except the `Ord` tie-break.
  - **Mutants, both killed:**
    - `S3e-local-path-stamps-origin`;
    - `S3e-real-group-dedupe`: the state machine's duplicate check removed,
      killed by the 3-node test alone.
    - `F3-forwarder-sends-incarnation` was regenerated on the new lines.
  - **Adversary review: merge with follow-ups.**
    - **F1, fixed:** only the Linux 3-node test killed the stamp mutant;
      the unit test's event already carried the origin's id. The
      leader-local unit test now commits an event with `NodeId(0)`, and the
      mutant dies under that test alone.
    - **F2, fixed in part:** the Raft ports are reserved by bind-then-drop
      and the listener handles were discarded, so a failed bind showed only
      as a 30 s "no leader". The test now fails at once, naming the exited
      listener. The reviewer saw 2 failures in a first batch of 48 runs, 16
      at a time; 320 more concurrent runs passed. The cause is unconfirmed,
      though a port race is likely. CI runs one copy.
    - **F3, recorded:** node 1 initializes the group and led in 20 of 20
      runs, so the test shows path independence only with voter 1 leading.
      A leadership move before the follower's commit turns that write
      local; it still matches, but witnesses no forwarding. The raw retry
      always crosses mTLS, and a move before it panics loudly rather than
      passing falsely.
    - **F4, fixed:** two overstated record sentences (above).
    - **F5, owed to 2d (analyst):** D32c's admin JSON documents `null` for
      a local record. The forwarder's local path stores the node's own
      fabric id, so once 2d routes every event through the forwarder no
      record is `null`. Settle D32c against S3e F7(a) when 2d lands.
    - **F6, information:** `S3e-real-group-dedupe` is the same edit as
      `D29a-origin-dedupe`. It is kept as the witness that the 3-node test
      kills it alone.
  - **Not done here:** 2d (mounting the handler and switching forwarding
    on in the runtime, with D39a's plaintext dev/test `declared_origin` and
    D39b's 3-node BDD), and `add_voter` addresses (S3a review F3).
- **D29a step 2d, architect design (2026-12-21), recorded before
  building:** swap the runtime's in-memory `AuditLog` for the replicated
  audit group and switch forwarding on.
  - **Lemma:** I-A1 (route (a), immediate-class records committed before
    their effect), with I-A2 (tenant export) and I-WA8 (one record per
    occurrence). No kernel moves, so no `make verify-lean` is expected.
  - **Today, checked:** `runtime.rs:1511` builds one `AuditLog` per node;
    `audit_for_ui` hands it to the admin readers; nothing builds
    `OpenRaftAuditStore`, `AuditForwardHandler` or `AuditForwarder`
    outside tests. `StorageAdminService` is served at `runtime.rs:3936`,
    on the management listener when `KISEKI_MGMT_ADDR` is set and the
    data listener otherwise. `admin_forward_peers` (`config.rs:453`)
    already chooses between those peer lists for node-to-node admin calls.
  - **Slices:**
    - **2d-1, adapter:** `ReplicatedAudit` in `kiseki-server`, implementing
      `AuditOps` over an `OpenRaftAuditStore` and an `AuditForwarder`.
      - `append_committed` awaits `AuditForwarder::commit`. `Applied` and
        `Duplicate` are `Ok`; `Unavailable` and `Refused` are
        `AuditError::Unavailable`, so the caller aborts the effect.
      - `append`, the non-immediate class, spawns the same commit and logs
        a failure; it cannot report one.
      - The reads (`query`, `tip`, `total_events`, `tenant_export`) serve
        this replica's applied state. `AuditOps` reads are synchronous,
        and the state sits behind a tokio mutex. The adapter needs
        synchronous read access without blocking a runtime thread; how
        is decided while building and recorded then.
      - A follower's reads may trail the leader. That is acceptable for
        admin queries; it is not a commit path.
    - **2d-2, D39a:** `ForwardAuditEventRequest.declared_origin`
      (string, field 8). The handler honours it only when the call has no
      client certificate and the profile is `dev` or `test`. Otherwise
      the origin is the certificate, as now, and a production plaintext
      forward is refused. A plaintext `ForwardTransport` is used only when
      the node runs without TLS.
    - **2d-3, runtime:**
      - Build the group with `OpenRaftAuditStore::open(node, raft_peers,
        data_dir, registry)`: the multiplexed listener in multi-node, the
        stub network single-node.
      - Mount `AuditForwardHandler` on `StorageAdminGrpc` before the group
        can elect, so FAILED_PRECONDITION is never the answer of a node
        that can lead (S3e review F7(c)).
      - Build the forwarder with origin `ForwardOrigin { raft_id:
        cfg.node_id, fabric_id }`. The fabric id is the certificate's
        `ROLE_FABRIC` id, which S3b's self-binding check already ties to
        `cfg.node_id` in production (F7(a)). On plaintext it is this
        node's own Raft peer host. Peers come from `admin_forward_peers`.
      - Replace `audit_store` and `audit_for_ui` with the adapter. Retire
        the standalone `spawn_rpc_server`.
    - **2d-4, D39b:** the 3-node forwarding BDD scenario on
      `ClusterHarness`.
  - **Preconditions from the S3e review F7, against this design**
    (corrected after the 2d-1 review, F4): (a) S3b's self-binding, in
    production with TLS only; (b) S3c's window, but the leader's local
    path is still unthrottled, owed to 2d-3; (c) mount order, in 2d-3;
    (d) `audited` never calls `append_committed` twice for one event;
    (e) accepted.
  - **Owed analyst question, settled at 2d-3:** D32c documents a `null`
    origin for a local record, but every record will carry one through
    the forwarder (S3e review F5).
- **D29a 2d-1 built (2026-12-21, branch `parity/audit-2d`):**
  `ReplicatedAudit` (`kiseki-server/src/replicated_audit.rs`), `AuditOps`
  over the replicated group. It has no production caller until 2d-3.
  - **Writes:**
    - `append_committed` awaits `AuditForwarder::commit`. `Applied` and
      `Duplicate` are `Ok`; any failure is `AuditError::Unavailable`.
    - `append` spawns the same commit on the runtime captured at
      construction and logs a failure.
    - The adapter changes nothing in the event. The group's `append_from`
      already stamps a zero timestamp (ADR-057 §4) and records the origin
      from the command, on both paths. A first draft stamped in the
      adapter too; its mutant survived, so that stamp was removed.
  - **Reads, the design's open question, decided:** the audit state
    machine's shared state moved from a tokio mutex to a std mutex.
    `OpenRaftAuditStore`'s readers (`query`, `tip`, `total_events`,
    `tenant_export`, `event_count`, `health`) are now synchronous, and the
    adapter calls them directly.
    - A std guard cannot be held across an await, so `apply` takes the
      lock per entry; each entry is still applied whole.
    - `build_snapshot` copies under the lock, then serializes and persists
      after releasing it, so a reader never waits on that disk write.
      `get_current_snapshot` still clones and serializes under the lock,
      and on restart reads the disk under it.
    - Poison is fatal (`lock_or_die`). `kiseki_common::locks` names Raft
      state as a data-path lock. A panic can leave an entry half-applied,
      since `last_applied_log` is set before `apply_command`. The release
      profile aborts on panic anyway.
  - **Tests, failing first:**
    - `an_immediate_record_is_committed_before_it_resolves`: readable
      straight after `append_committed`, stamped, the origin in the admin
      query, none in the tenant export;
    - `a_background_record_is_committed`;
    - `without_a_commit_the_immediate_path_fails`: a leaderless group fails
      within the deadline and commits nothing.
    - The 77 existing audit and forwarding tests pass with the synchronous
      readers.
  - **Mutants, all killed:** `2d1-committed-fails-closed`,
    `2d1-duplicate-is-committed` (added after review F9),
    `2d1-background-committed`, `2d1-reads-this-replica` (it empties
    `tenant_export`; a single node cannot tell a local read from a leader
    read),
    `2d1-zero-time-stamped-centrally`. `D29a-origin-snapshot` was
    regenerated. Two candidates were discarded as equivalent: removing the
    guard's drop before the responder send, and clearing the event's
    `origin_node` in the adapter. The second was removed from the code.
  - **Adversary review of 2d-1: merge with follow-ups.** Nothing in 2d-1
    breaks a state-machine invariant: apply is atomic per entry,
    snapshot meta and data agree, and a mid-batch snapshot is legal in
    openraft. The serious findings concern the 2d design and a
    pre-existing race.
    - **F1, pre-existing, escalated:** a snapshot build and an install can
      regress the persisted snapshot, or tear it through their shared
      temp file. See
      `specs/escalations/2026-12-21-snapshot-build-and-install-can-regress-the-persisted-snapshot.md`.
      It is the next item after 2d-1.
    - **F2, design, owed to 2d-3:** the admin audit view
      (`fan_out_audit`, `web/admin_extra.rs`) fetches every peer's audit
      and dedupes on `(node_id, tenant_id, sequence)`. Once every node
      serves the same replicated log, each record appears once per node.
      2d-3 must retire that fan-out, or rekey its dedupe, for the
      replicated log.
    - **F3, design, owed to 2d-3 (architect):** `append`, the background
      class, gives up after the forwarder's 15 s deadline and only logs
      the failure. D32b says a record is never dropped.
      - Concrete cases: the startup plaintext-NFS record
        (`runtime.rs:3223`) is lost if the group takes more than 15 s to
        elect. `native_audit.rs` records every refused connection, with no
        local limit, so an outsider can drive a follower into the leader's
        rate limit; each event then retries for 15 s and is dropped.
      - 2d-3 must decide how the background class waits without
        dropping, within one boot (an in-process queue does not
        contradict the per-boot incarnation), and how it bounds memory.
    - **F4, design, corrected:** the preconditions line above overstated
      F7.
      - (b) S3c fixed only the window. The leader's local path still
        bypasses the limiter, so its own background appends can push more
        than `ORIGIN_WINDOW` keys through one retry horizon. A timed-out
        local attempt that did apply can then land twice (I-WA8). This is
        owed to 2d-3, together with F3.
      - (a) holds only in production, with TLS and identical peer lists
        (S3b review F5). On plaintext, 2d-3's origin is this node's own
        peer host, and nothing cross-checks it with the leader. D39a's
        `declared_origin` path in 2d-2 must state that limit.
    - **F5, fixed:** the test comment claimed a read straight after
      `append_committed` always sees the record. That holds on the leader
      only, so the 2d-4 BDD must not read on a follower without waiting.
    - **F6, recorded:** waiters now block worker threads, where before
      they parked. Hold times are unchanged: `query` scans a whole shard,
      `tenant_export` clones and sorts one, and `get_current_snapshot`
      serializes everything. A large export can delay apply past
      `append_committed`'s deadline; that fails closed, at a cost to
      liveness. No critical section contains an await.
    - **F7, fixed:** the poison comment was false and against the
      convention. Poison is now fatal (`lock_or_die`).
    - **F8, recorded:**
      - Each `append` spawns its own task, so two background records from
        one caller may commit out of order. `AuditLog` kept call order.
      - After runtime shutdown a spawned append is dropped without a log.
      - `new` panics outside a runtime.
      All of these go to 2d-3 with F3.
    - **F9, fixed in part:** `append_committed` treating `Duplicate` as a
      failure survived; `a_duplicate_counts_as_committed` and the mutant
      `2d1-duplicate-is-committed` now cover it. A `build_snapshot` that
      reads its meta in a second lock acquisition, a torn snapshot under a
      concurrent apply, still survives every test. It is owed with F1's
      concurrency test.
- **2d-1 review F1 fixed (2026-12-21, branch
  `fix/snapshot-persist-monotonic`):** a persisted snapshot can no longer
  regress or tear.
  - **Lemma:** I-A1, and log-shard durability (I-L), since both use the
    shared `kiseki_raft::snapshot_file::persist_snapshot`. No kernel or
    bridge moved, so `make verify-lean` was not run.
  - **Rule:** writes to one snapshot path are serialized process-wide. A
    write whose `last_log_id` index is below the file's is skipped, and an
    unreadable file is replaced.
  - Tests, mutants and what remains are in
    `specs/escalations/2026-12-21-snapshot-build-and-install-can-regress-the-persisted-snapshot.md`.
  - **Still owed from 2d-1 review F9:** a `build_snapshot` that reads its
    meta in a second lock acquisition, a torn snapshot under a concurrent
    apply, survives every test.
- **D29a 2d-2 built (2026-12-21, branch `parity/audit-2d2`), D39a:**
  a plaintext dev or test cluster can forward audit records.
  - **Lemma:** I-A1. No kernel or bridge moved, so `make verify-lean` was
    not run.
  - **Wire:** `ForwardAuditEventRequest.declared_origin` (string, field 8).
  - **Handler:**
    - A certificate's fabric id always wins, and a declaration beside one
      is ignored.
    - With no certificate, a production leader refuses the call ("a
      plaintext forward is refused under the production profile (D39a)").
    - A dev or test leader binds the declaration to exactly one voter, as
      it would a certificate's id. The rate limit and every later step
      apply unchanged.
    - No certificate and no declaration is refused.
  - **Transport:** `GrpcForwardTransport::plaintext(peers, fabric_id)`
    dials without TLS and sets `declared_origin` on every request. The
    mTLS transport never sets it.
  - **Trust, as D39a accepted:** the declaration is unauthenticated. On
    plaintext any caller that can reach the listener can claim any voter's
    origin. The 2d-1 review's F4(a) caveat applies: nothing cross-checks a
    plaintext node's own origin with the leader. ADR-025's
    `ForwardAuditEvent` amendment now says so; "the request carries no
    origin" was true only over mTLS.
  - **Tests, failing first:**
    - `a_declared_origin_binds_only_on_plaintext_outside_production`
      (handler): dev binds and commits; an unbound declaration and a bare
      call are refused; a certificate beats a declaration; production
      refuses, naming the rule.
    - `a_plaintext_dev_forward_declares_its_origin`: a real plaintext
      gRPC connection, dev and production.
  - **Mutants, all killed:** `2d2-production-refuses-plaintext`,
    `2d2-certificate-wins`, `2d2-plaintext-declares`,
    `2d2-declared-is-bound`. `D38b-S3d-handler-unique` and
    `S3e-local-path-stamps-origin` were regenerated on the new lines.
  - **Not here:** choosing the transport at runtime (2d-3: plaintext only
    when the node runs without TLS) and the startup refusal of a
    production node without TLS, if one is not already enforced. That is
    to be checked in 2d-3.
  - **Adversary review of 2d-2: merge with follow-ups.** No path lets a
    production node honour a declaration. Every gRPC listener, the
    management one included, requires a client certificate at the
    handshake, and under TLS `StorageAdminAuthz` refuses a call without
    one before the handler runs. So "no certificate" means plaintext today.
    - **F1, fixed:** stale text. ADR-025 still said the handler "requires
      mTLS … D39a is owed", contradicting the next bullet. The proto field
      7 comment and the `AuditForwardHandler::new` doc were also stale.
    - **F2, owner-visible note (D39a), and one part fixed:** in dev and
      test a declaration can suppress another node's genuine records, not
      only forge them. "Claim any voter's origin" understated it.
      - **Pre-claiming a key:** `origin_incarnation` travels in the clear,
        so a sniffer can send nX's next key first. nX's real forward is
        then answered `Duplicate`, which the forwarder takes as committed,
        and the record is lost.
      - **Evicting a window:** rotating more than `MAX_INCARNATIONS`
        incarnations under nX evicts nX's live window, so nX's retries can
        apply twice.
      - **Using up a budget:** flooding as nX exhausts nX's rate budget
        until its forwards fail.
      - **Reach:** with `KISEKI_MGMT_ADDR` unset, StorageAdminService sits
        on the plaintext data listener, so any workload on the data
        network has this reach.
      - D39e ("`origin_node` is the authenticated FQDN") does not hold for
        records committed by declaration, and nothing marks them.
      - **Fixed:** a forward bound to the leader's own id is now refused,
        under any identity. The leader appends its own records locally, so
        such a forward is never real.
      - All of this stays inside D39a's "unauthenticated", dev and test
        only. It is recorded so the owner sees the full consequence. No
        question is open.
    - **F3, fixed:** a mutant letting a declaration rescue a certificate
      with no unique fabric id survived; in production that would break
      D39a. The handler test now pairs such a certificate with a
      declaration. Mutant `2d2-declaration-never-rescues-a-certificate`.
    - **F4, fixed:** "the mTLS transport never declares" was untested.
      `only_the_plaintext_transport_declares` now covers it. Mutant
      `2d2-tls-transport-never-declares`.
    - **F5, precondition for 2d-3:** the handler cannot tell "no
      certificate" from "plaintext". That is sound only while every TLS
      listener requires client certificates. And 2d-3 must derive
      `production` from `Profile::from_env()?.is_production()`, which fails
      safe on an unset profile: a hard-coded value, or one derived from
      `cfg.tls.is_none()`, would fail open. The 2d-3 review checks that
      line.
    - Mutant `2d2-no-self-binding` covers the F2 fix.
      `D38b-S3d-bind-before-limit` and `D38b-S3d-leader-only` were
      regenerated.
- **D29a 2d-3, architect addendum (2026-12-21), before building:** the
  2d-1 review's F3, F4(b) and F8 are settled as follows. 2d-3 splits into
  three slices.
  - **2d-3a, forwarder:**
    - **Commit until committed:** `AuditForwarder` gains a commit that
      takes one key and retries it with no overall deadline, so a record is
      never given up on and never re-keyed. Re-keying after an `Err` is
      what S3e F7(d) forbids, since it can double-apply.
    - **The leader's own path is rate limited:** the local path is charged
      against a limiter keyed by its own Raft id, with D32b's numbers, and
      exhaustion is retried like a remote `RESOURCE_EXHAUSTED`. This
      closes F4(b): every origin's rate, the leader's included, now fits
      the `ORIGIN_WINDOW` arithmetic.
  - **2d-3b, background class:** `ReplicatedAudit::append` hands records
    to one ordered committer per node, a queue drained by a single task
    that commits each with 2d-3a's commit-until-committed.
    - Call order is kept (F8).
    - Nothing is dropped while the process runs (F3, D32b).
    - The queue is unbounded. The default it replaces, the in-memory
      `AuditLog`, already keeps every record in memory, so this widens no
      exposure.
    - On shutdown the records still queued are lost, and their count is
      logged. Once the switch-over is on, a restart already loses what has
      not committed.
  - **2d-3c, runtime:** the wiring in the design above. Also:
    - retire `fan_out_audit` for the replicated log (F2);
    - derive `production` from `Profile::from_env()?.is_production()`
      (2d-2 F5);
    - choose `GrpcForwardTransport::plaintext` only when the node runs
      without TLS.
  - **Owed owner question, D40 (does not block 2d-3):** should the
    background queue be bounded?
    - D32b says a record is never dropped. An outsider can drive the
      native auth-failure records, so an unbounded queue is a memory
      exposure under a flood, as the in-memory log is today.
    - The alternative: a bound, with fail-visible coalescing ("N records
      not committed: queue full", committed when space frees) plus a
      metric.
    - **Recommend:** keep unbounded until a measured flood shows the
      need, and coalesce repeated auth failures per peer at the emitter.
      That bounds the outsider's reach without dropping a distinct event.
- **D29a 2d-3a built (2026-12-21, branch `parity/audit-2d3`):**
  `AuditForwarder` changes per the 2d-3 addendum.
  - **Lemma:** I-A1. No kernel or bridge moved.
  - **`commit_until_committed`:** a commit with no deadline that keeps one
    key until it commits.
    - A refusal is logged at error, then retried after one attempt
      timeout, since the group may be reconfigured.
    - Every await is bounded by one attempt.
    - It returns `Err` only when this boot's origin sequence is exhausted.
    - `commit`, with a deadline, keeps its retry and timeout behaviour, but
      on a leading node it is now rate limited (below). Both share one
      loop, `commit_by`.
  - **The leader's own path is rate limited:** it is charged against a
    `ForwardLimiter` keyed by its own Raft id, with D32b's numbers.
    Exhaustion is retried like a remote `RESOURCE_EXHAUSTED` ("this node's
    own audit rate is exhausted (D32b)"). Its retry-horizon arithmetic
    alone does not close 2d-1 review F4(b) once a commit has no deadline;
    the key window below does.
  - **Tests, failing first:**
    - `without_a_deadline_a_record_outlasts_outages_and_refusals`: an
      outage longer than the deadline, then a refusal, then a commit, with
      one key throughout.
    - `the_leaders_own_records_are_rate_limited`.
  - **Mutants, all killed:** `2d3a-refusal-retried-without-deadline`,
    `2d3a-no-deadline-outlasts`, `2d3a-local-path-rate-limited`. A
    re-keying mutant duplicated `D38b-S3e-same-origin-key` and was
    dropped. All eleven `D38b-S3e-*` patches went stale on the new loop
    and were regenerated, all killed.
  - **Adversary review of 2d-3a: merge with follow-ups.** F1 was to be
    resolved before 2d-3b. It is fixed here instead.
    - **F1, high, fixed (a double apply):** with no deadline, the dedupe
      window's arithmetic, sized for a 15 s horizon, no longer held. A
      retried key could fall out of `ORIGIN_WINDOW` while newer keys from
      the same origin committed, and then apply again. The review gave two
      paths: rate starvation of a background retry, and a local append of
      an oversized record that the handler then refuses.
      - **Fix:** the forwarder tracks its unresolved keys and never issues
        one `ORIGIN_WINDOW` or more past the oldest. That is a bound in
        keys, not time.
      - **Effect:** a deadline commit fails closed ("audit key window
        full"); a commit with no deadline waits.
      - A key leaves the set however its commit ends, a dropped future
        included (a drop guard).
      - The bound also makes the rate and horizon arithmetic, and S3d F5's
        per-election bursts, irrelevant to correctness for an honest
        forwarder. A plaintext declaration (2d-2 F2) is not one.
      - The `ORIGIN_WINDOW` and `MAX_INCARNATIONS` comments were updated
        (F6).
    - **F2, the content half fixed:** the handler's content checks are now
      one function, `parse_forwarded`. The forwarder runs it before issuing
      any key, on both paths.
      - So a record the forwarder accepts is never refused for its content.
      - The local path appends nothing the handler would refuse.
      - A rejected record returns `Refused("invalid record: …")` with no
        key spent, so a substitute is safe.
      - **Owed to 2d-3b:**
        - commit a visible substitute for such a record ("record not
          committed: reason");
        - for node-class refusals (`PERMISSION_DENIED`, …), block the
          queue and raise a gauge, rather than logging per record.
    - **F3, fixed:** the claim "exhaustion is retried" was untested; a
      mutant returning at once survived.
      `the_leaders_own_rate_exhaustion_is_retried` empties the bucket and
      lets it refill mid-call.
    - **F4, fixed:** surviving mutants M2–M4.
      - M2: `without_a_deadline_a_refusal_pauses_one_attempt`. A first
        version timed 80 backoffs and the mutant survived on scheduler
        slack.
      - M3/M4: `without_a_deadline_a_hung_lookup_is_retried`.
      - M5, the clamp of the pause to the deadline, is pre-existing and
        not covered.
    - **F5:** the per-origin bucket is per leader instance, so each new
      leadership brings a fresh burst (S3d F5). Now load control only: the
      key window, not the rate, protects dedupe.
    - **F6, fixed:** record wording.
    - **Tests added:**
      - `no_key_is_issued_a_window_past_the_oldest_unresolved`;
      - `an_abandoned_key_leaves_the_window`;
      - `an_invalid_record_is_refused_before_a_key`;
      - the three above.
    - **Mutants, all killed:** `2d3a-key-window-gates` (the boundary, `>`
      for `>=`), `-resolved-key-leaves`, `-forwarder-prechecks`,
      `-refusal-pauses`, `-no-deadline-attempt-bounded`,
      `-rate-exhaustion-retried`. Regenerated on moved lines:
      `D38b-S3d-rate-limit`, `-tenant-byte-order`, `-tenant-len`,
      `F3-forwarder-sends-incarnation`, `F3-handler-refuses-unset`.
- **D29a 2d-3b built (2026-12-21, branch `parity/audit-2d3b`, stacked on
  2d-3a):** background records go to one ordered committer per node.
  - **Lemma:** I-A1. No kernel or bridge moved.
  - **The committer:** `ReplicatedAudit::append` queues the record on an
    unbounded channel (D40 is owed). One task drains the queue, committing
    each record with `commit_until_committed`.
    - **Order:** call order is kept (2d-1 F8).
    - **Never dropped while the process runs:** an outage longer than the
      immediate class's deadline is outlasted (2d-1 F3, D32b).
    - **Depth:** `pending()` reports accepted, unresolved records. The
      metric that exports it is wired in 2d-3c.
    - **Shutdown:** when the task ends with records unresolved, their
      count is logged as lost. This log is not tested.
    - **Committer stopped:** if `append` finds the committer gone, it logs
      the record as not committed.
  - **A refused record:** a record refused for its content (refused before
    any key, 2d-3a) is replaced by a substitute that keeps its type and
    tenant. The substitute's actor is truncated on a character boundary,
    and its description is "a record was not committed: <reason>". The
    2d-3a review's F2 substitute is done.
  - **A node-class refusal** (`PERMISSION_DENIED`, `UNAUTHENTICATED`,
    `FAILED_PRECONDITION`) blocks the queue, which is correct: every record
    would be refused. (A leader's content refusal is not node-class; see
    the review's F1 below.) The head record logs
    once per attempt timeout, not once per record, and `pending()` grows.
    The gauge is 2d-3c.
  - **No runtime:** `ReplicatedAudit::new` returns an error outside a
    tokio runtime instead of panicking (2d-1 F8).
  - **Throughput:** commits are sequential, one Raft round trip per
    background record. This is not measured. Immediate records do not
    queue behind them.
  - **Tests, failing first:**
    - `background_records_commit_in_call_order`: the first key's append
      is slow. A first version without the slow key let the unordered
      mutant survive.
    - `a_background_record_outlasts_the_deadline`;
    - `a_refused_background_record_leaves_a_substitute`;
    - `outside_a_runtime_it_is_an_error`.
  - **Mutants, all killed:** `2d3b-ordered` (one task per record, the old
    behaviour), `2d3b-no-deadline`, `2d3b-substitute`,
    `2d3b-substitute-keeps-type`, `2d3b-substitute-truncates`,
    `2d3b-no-runtime-is-error`.
  - **Adversary review of 2d-3b: merge with follow-ups.** No loss or
    double commit while the process runs. The substitute is never
    committed for a record that was applied. No self-deadlock: a refused
    original holds no key, and the committer holds at most one.
    - **F1, medium, fixed by architect default (2026-12-21):** a leader's
      `INVALID_ARGUMENT` is about one record, not the node. A version skew
      can produce one, for example an event type the leader does not know.
      Retried forever, it blocked every later background record. After
      32,768 further keys, the head's held key would also fail every
      immediate record on the node.
      - **Decision:** with no deadline, a leader's `INVALID_ARGUMENT` now
        ends the retry as `Refused`, and the committer commits a substitute.
        The handler returns it only from step 5, before its append.
        - An earlier attempt with the same key may have reached a
          different leader that accepted it. So this substitute says the
          record "may not have been committed".
        - The forwarder's own pre-check now has its own variant,
          `ForwardFailure::Invalid`. It is refused before any key, so its
          substitute says the record "was not committed".
        - Node-class codes keep blocking.
      - No two Confirmed invariants conflict here: D32b forbids dropping,
        and the hedged substitute drops nothing silently.
    - **F2, medium, design, added to D40:** a flood's cost is commit lag,
      not only memory.
      - **Measured (single node, local path):** 20,000 appends drained in
        18.1 s, the 2,000 burst and then exactly the 1,000/s D32b local
        rate.
      - A sustained flood above 1,000/s of native auth failures delays
        every later background record from the node, admin and lifecycle
        records included, by backlog/1000 seconds after the flood ends: a
        1-hour flood at 10k/s leaves about 9 h of lag. The backlog is lost
        on restart.
      - Immediate records did not queue behind it: 6 of 6 committed in
        0.5–1.2 ms with 15,533 pending.
      - D40's recommendation, coalescing at the emitter, addresses this.
    - **F3, fixed:** three surviving mutants are now killed.
      - The substitute committed with a deadline:
        `a_substitute_outlasts_the_deadline`.
      - `fetch_sub` before the commit, so `pending` missed the head:
        `pending_counts_the_record_in_flight`.
      - The send-failure path not uncounting:
        `with_the_committer_stopped_an_append_is_not_pending`.
      - Still untested: the substitute-failed log branch, and the
        sequence-exhausted arm.
    - **F4, fixed:** `Draining::drop` now closes the receiver before
      counting, so an append racing shutdown fails visibly (logged) instead
      of landing in a buffer about to be dropped. Not tested.
    - **F5, acknowledged:** dropping `ReplicatedAudit` does not stop a
      committer whose head is stuck. It holds the forwarder and store until
      runtime shutdown, which cancels it cleanly. In production the adapter
      lives as long as the runtime.
    - **F6, fixed:** `pending` is "accepted and not yet resolved, the one
      being committed included". A record given up and logged is
      resolved.
    - **Tests added:** `a_leaders_content_refusal_leaves_a_hedged_substitute`
      (the next record is not blocked);
      `without_a_deadline_a_content_refusal_ends_the_retry` (forwarder);
      and the three above.
    - **Mutants, all killed:** `2d3b-content-refusal-ends-retry`,
      `-substitute-hedged`, `-substitute-no-deadline`,
      `-pending-counts-head`, `-send-failure-uncounted`. Regenerated on
      moved code:
      - `2d1-background-committed`: now "never queued", since the old
        spawn line is gone;
      - `2d3a-forwarder-prechecks`, `2d3a-refusal-retried-without-deadline`;
      - `2d3b-no-deadline`, `-substitute`, `-substitute-keeps-type`,
        `-substitute-truncates`.
- **D29a 2d-3c built (2026-12-21, branch `parity/audit-2d3c`, stacked on
  2d-3b):** the runtime serves the replicated audit log. The in-memory
  `AuditLog` is no longer the server's audit store.
  - **Lemma:** I-A1, durability and the commit path. No kernel or bridge
    moved.
  - **The group:**
    - **Multi-node:** opened with `OpenRaftAuditStore::open` on the
      dedicated Raft runtime, sharing the multiplexed listener's registry,
      right after the control-plane group (ADR-041; mixing runtimes
      deadlocks openraft).
    - **Single node:** `OpenRaftAuditStore::new` with its own peer entry,
      on the stub network.
    - Both are durable under `KISEKI_DATA_DIR/raft`.
  - **Writes:**
    - `ReplicatedAudit` over the group and an `AuditForwarder`, with the
      origin `{ cfg.node_id, the host of its own Raft peer entry }`
      (`localhost` with none). Peers come from `admin_forward_peers`.
    - **Transport:** with TLS, the mTLS transport from the node's own CA,
      certificate and key; without TLS, the D39a plaintext transport.
    - **Production flag:** the handler's flag is
      `Profile::from_env()?.is_production()`, which fails safe on an unset
      profile (2d-2 F5).
  - **Handler:** mounted on `StorageAdminGrpc` when it is built, before
    the server serves, so a node with an audit group never answers
    `FAILED_PRECONDITION` (S3e F7(c)).
  - **Architect default, startup refusal:** a production multi-node node
    without TLS refuses to start ("…needs TLS: … the leader refuses a
    plaintext forward in production (D39a)"). Its leader would refuse
    every follower's audit forward, so every audited action on a follower
    would fail. This settles 2d-2's "a production node without TLS, if not
    already refused", which it was not. The BDD harness and every compose
    file set `KISEKI_PROFILE`, so neither is affected by the profile. The
    GCP perf cluster sets no profile and no TLS, so it is now refused at
    boot. S3b F6 records that it did not serve before either.
  - **Admin view (2d-1 F2):** `AuditOps::is_replicated` (default false;
    `ReplicatedAudit` true). `/admin/audit/query` does not fan out over a
    replicated log: the replica is the cluster view, and may trail the
    leader. A per-node log still fans out.
  - **Gauge:** `kiseki_audit_background_pending`, sampled from
    `ReplicatedAudit::pending()` every 5 s.
  - **D32c, the owed analyst question, settled:** every record now carries
    its origin, the local path included, so D32c's `null` origin for a
    local record no longer occurs. The field stays nullable for records
    committed before 2d-3c and through `append_event`. This is recorded
    here; no invariant changes.
  - **Not done:**
    - `spawn_rpc_server` stays for its tests; the runtime never called it.
    - The 3-node BDD is 2d-4.
    - Nothing unit-tests the wiring lines themselves (the handler mount,
      the production flag, the group's runtime). 2d-4 exercises them on
      real binaries, and the review reads them.
  - **Tests:**
    - `a_production_cluster_without_tls_refuses_to_start`;
    - `the_audit_origin_is_the_own_peer_host`;
    - `the_replicated_log_is_not_fanned_out`;
    - `is_replicated` asserted on the real adapter.
  - **Mutants, all killed:** `2d3c-replicated-not-fanned-out`,
    `2d3c-adapter-is-replicated`, `2d3c-prod-plaintext-refused`,
    `2d3c-origin-own-host`.
  - **Tier 2 on the first 2d-3c commit: 6 of 411 scenarios failed**
    (`target/bdd-2d3c.log`; the slow unit stage first lost
    `committer_spawn_incorporates_intent_into_the_log` to load: it passed
    3 of 3 alone and `kiseki-log` is untouched). The adversary review
    reached the same causes independently.
    - **Review verdict: do not merge.** It reproduced F1 on HEAD: 3 runs
      failed, and the parent commit passed.
  - **Review F1, high, fixed (architect default, dev and test only):** the
    harness lists every voter as `127.0.0.1:<port>`. A plaintext follower
    declared `127.0.0.1`, which names every voter, so the leader refused
    it as ambiguous, a node-class refusal.
    - **Effect:** every follower's background queue blocked, and its
      immediate records failed. That is why the repair records were
      missing, drains were not done, and the cross-tenant opt-in was
      turned off.
    - **Fix:**
      - `bind_declared_origin`: a declared `host:port` binds the one voter
        at exactly that address. A bare host binds as a certificate's id
        would.
      - `audit_origin_fabric_id`: a node whose host another voter shares
        uses its full peer address, so the local and forwarded paths
        record the same origin.
      - Production never reads a declaration, and refuses IP and shared
        hosts at startup, so it is untouched.
      - Under TLS, a loopback cluster would still be ambiguous, since
        certificates carry hosts. This is not exercised.
  - **Review F2, high, fixed:** with neither `KISEKI_MGMT_ADDR` nor
    `KISEKI_FABRIC_PEERS` set, as in the compose clusters and the GCP
    script, `admin_peers` was empty, so a follower had no address for the
    leader. `audit_forward_peers` now fills each missing voter from its
    Raft host and the data port, as the fabric peers are derived. With a
    management listener, `admin_peers` already lists every voter.
  - **Review F3, fixed in the steps:** a background record is not readable
    straight after `append`; the probe missed 200 of 200. The three repair
    steps now poll the replica, for up to 10 s, through
    `audit_events_on_node_once`.
    - Steps that read an immediate record on a node that is not the audit
      leader still read once (2d-1 F5). They passed in the rerun.
  - **The cross-tenant posture record (D29d(d), route (a)) was refused at
    boot:** the group cannot commit before a majority is up, so its
    15-second deadline ran out and the opt-in was switched off for the
    process.
    - **Fix:** the record is retried in the background until it commits.
      Cross-tenant reads stay refused until then (a shared
      `cross_tenant_posture` flag). Route (a) holds: the downgrade takes
      effect only after its record.
    - Each retry is a new commit, so a timed-out attempt that did apply
      can leave a second posture record. That is benign, and recorded.
    - **Tests:** `the_audit_downgrade_applies_only_once_recorded`, updated,
      and `the_audit_downgrade_record_is_retried_until_committed`, which
      refuses once and then commits.
    - **Mutants, killed:** `2d3c-posture-gates-reads`,
      `2d3c-posture-retried`.
  - **Review F4, fixed:** `audit_transport_verdict` now runs next to
    `startup_peer_verdicts`, before the node joins any group.
    `production_refuses_a_cluster_without_tls_at_startup` (an integration
    test on the binary) asserts the message and that no group came up.
  - **Review F5, fixed:**
    - `docs/admin/dashboard.md`: no in-memory warning, and no fan-out
      description for the replicated log.
    - `docs/api/cli.md`.
    - Escalation `2026-12-15-shipped-surfaces-violate-the-theorem.md` #4
      is marked fixed in code.
  - **Review F6, in part:** the refusal call site is now covered (above,
    mutant `2d3c-verdict-called-early`), as are `audit_origin_fabric_id`'s
    IPv6 and malformed fallbacks. The handler mount, the production flag,
    the transport choice and the gauge sampler are still covered only by
    Tier 2 and review.
  - **Review F7, recorded:**
    - A node restarted from single-node into multi-node with the same data
      directory keeps a one-voter audit group.
    - A voter added later never joins the audit group (`add_voter`,
      S3a F3), so every audited action on it now fails closed.
    - Both are owed with `add_voter`.
  - **Mutants added, all killed:** `2d3c-peers-derived`,
    `2d3c-origin-shared-host-address`, `2d3c-declared-address-binds`,
    `2d3c-verdict-called-early`. Regenerated on moved lines:
    `2d2-certificate-wins`, `2d2-declaration-never-rescues-a-certificate`,
    `2d2-declared-is-bound`, `2d2-production-refuses-plaintext`,
    `2d3c-origin-own-host`, `D38b-S3d-bind-before-limit`,
    `D38b-S3d-handler-unique`.
  - **Tier 2 after the fixes: 409 of 411 passed** (`target/bdd-2d3c.log`,
    2026-12-21); `make` rc=0, and lemma-obligations is unchanged (9
    ENFORCED, 17 WIRED, 19 UNBUILT). The two failures:
    - The throughput scenario (`multi-node-raft.feature:272`, "Raft write:
      Unavailable") is the known flake.
    - `multi-node-raft.feature:710`: node 5 of the 7-node drain cluster
      did not answer `/health` within 60 s.
      - It passed 3 of 3 runs alone. With server logs captured, the nodes
        started about 2.4 s apart and none waited on the audit group.
      - It is recorded as load-sensitive, but it was seen only on this
        branch, as was the 20-node timeout in the first run (that run also
        had F1). Each node now runs one more Raft group. If Tier 2 on
        `main` repeats it, that cost is the first suspect.
    - Seen in the logs, owed: at boot, a peer that has not yet registered
      the audit group answers its vote requests with `shard_retired`, not
      "not yet". The election succeeds on retry.
- **D29a 2d-4 built (D39b), 2026-12-21:** the 3-node forwarding scenario,
  `chunk-storage.feature`, "Every node's audit record reaches every
  replica with its origin (I-A1)", tagged `@lemma:I-A1`.
  - **What it does:** each node of a `ClusterHarness` cluster records a
    refused repair, so at least two records are forwarded by a follower.
    Then:
    - every node's replica must hold all three records, each exactly once;
    - each record must sit at the same sequence on every node;
    - each record must carry its recorder's origin, which is the full
      Raft peer address in the loopback harness (2d-3c review F1).
  - **The steps poll each replica for up to 10 s**, as 2d-1 F5 requires
    for reads on a follower.
  - **Runs:** passed 3 of 3 alone.
  - **BDD mutants, run on a rebuilt server binary, all killed:**
    - `2d4-follower-forwards`: a follower appends locally and never
      forwards.
    - `2d4-origin-is-bound`: the leader stamps a fixed origin.
    - `2d4-one-log-not-per-node`: each node serves its own in-memory log.
  - **Process finding:** the first mutant pass ran without rebuilding
    `target/debug/kiseki-server`, which the harness runs through
    `KISEKI_SERVER_BIN`. Two mutants survived for that reason alone.
    - `make` builds the binary, so the Tier 2 figures above stand.
    - A BDD mutant must rebuild the server before it counts.
  - **Not covered:** the certificate (mTLS) forward path on real
    binaries. The harness is plaintext, so that path has unit tests only.
- **2d-3c review F7, `add_voter`, built as a startup check (architect
  default), 2026-12-21:**
  - **Finding: no production path adds a voter to a running cluster.**
    - Every group's membership is `KISEKI_RAFT_PEERS` at first boot.
    - ADR-035's "(new) → Active, node joins cluster" transition is
      unbuilt; only shard-group learners move, through drain (#342).
    - So "a voter added later" has no code to fix. What does happen is a
      restart with other peers, and the audit group keeps its stored
      membership. The new voters never join, and every audited action on
      them fails closed. The same holds for single-node to multi-node, and
      for the reverse.
  - **Built:**
    - `OpenRaftAuditStore::stored_voters(within)` gives the stored voters.
      It is empty at once on a first boot, since the store now remembers
      `had_state`, so first boots pay no wait.
    - `audit_membership_verdict` compares the stored voters with the
      configured ones. Under production a mismatch stops the node; in dev
      and test it warns (D26c). The verdict runs once the group is open.
  - **Tests:**
    - `a_restart_keeps_the_stored_membership` (kiseki-audit) is the
      precondition. It found that `voters()` is empty right after a
      reopen, until the Raft core loads its state, hence the wait.
    - `a_changed_audit_membership_is_refused_in_production` (unit).
    - `a_changed_audit_membership_is_reported_at_startup`: the binary,
      with a seeded three-voter group, started single-node in dev.
  - **Mutants, killed:** `audit-membership-verdict`,
    `audit-membership-checked-at-boot`, `audit-stored-voters-after-restart`.
    `D29a-ii-downgrade` had gone stale with 2d-3c's posture rewrite and is
    regenerated on the retry loop; it is killed.
  - **Open:**
    - Node join (ADR-035), with the audit group's `add_learner` and
      promote as part of it, stays unbuilt and has no D-number.
    - The control and shard groups keep stored membership the same way,
      and nothing checks them. Recorded, not chased here.
    - The production refusal is unit-tested only. In production the
      binary needs TLS and FQDN peers before it reaches this check.
  - **Adversary review:** no legitimate restart is refused through the
    paths asked about. A purged log loads its membership from the snapshot
    meta, so the check still has a membership to compare after a purge
    (probed). The claim "no production path adds an audit or control
    voter" holds (grep).
    - **F1, medium, fixed:** the check said "multi-node" when there was
      more than one peer. The opening code also requires a node id above 0.
      - So node id 0 with several peers (also the default when
        `KISEKI_NODE_ID` is unset) opened a single-node group, passed its
        first boot, and was refused on every restart after that.
      - Both now use `runs_multi_node_raft`. The configured members come
        from `kiseki_audit::raft::initial_members`, the same function
        `open` initializes with.
      - Pre-existing and still open: node 0 with peers silently runs
        single-node at all.
    - **F2, medium, fixed:** nothing showed that a matching multi-node
      restart passes. `the_configured_audit_members_match_what_was_opened`
      now does (mutant `audit-configured-members-derived`, killed).
    - **F3, low, open:** the production refusal is unit-tested only.
    - **F4, fixed:** a timed-out read returned empty, which the check took
      as a first boot.
      - `stored_membership` now returns `FirstBoot`, `Voters` or `Unread`.
        `Unread` warns in every profile and is never refused.
      - Why not refuse: a node that saved a vote before any membership
        reached it holds state with no membership. The probe showed it
        waits the full 5 s and loads nothing, so refusing would stop a
        legitimate restart (mutant `audit-membership-unread-not-refused`,
        killed).
    - **F5, fixed:** a doc comment had been displaced; it is back on its
      test.
    - **F6, fixed:** addresses now count as well as ids, since the group
      dials the stored addresses (mutant
      `audit-membership-addresses-count`, killed).
  - **Mutants regenerated on moved lines, all killed:**
    `audit-membership-verdict`, `audit-membership-checked-at-boot`,
    `audit-stored-voters-after-restart`, `D29a-i`. The first attempt at
    `audit-membership-checked-at-boot` was killed only because it did not
    compile; it was rewritten, and the rewrite is killed by the binary
    test.
  - **Tier 2 on the pre-review commit: 410 of 412 passed**
    (`target/bdd-addv.log`). No node logged the membership warning. Both
    failures passed when rerun on the fixed binary:
    - the drain-learners scenario (`multi-node-raft.feature:710`), which
      also failed in 2d-3c's first run;
    - the single-server smoke start (S3 not ready within 30 s).
    - Load is the likely cause, but `:710` has now failed twice in full
      runs on these branches. Watch it on `main`.
  - **`make` flake, recorded:** the first `make` failed on
    `kiseki-log::intent_fan_targeted_topup::rotation_spreads_topup_load_across_peers`
    (the peers' pending counts were not `[4, 4, 4]`).
    - It passed 8 of 8 alone, and `kiseki-log` is untouched here.
    - The test assumes one flush per sequential submit within a 500 ms
      coalescer window. Load can break that assumption.
    - It is the second load-sensitive `kiseki-log` test this week, after
      `committer_spawn_incorporates_intent_into_the_log` (2d-3c). Both are
      owed a look.
- **Owed audit tests closed, 2026-12-21 (branch `parity/audit-window-prune`):**
  - **Lemma:** I-A1. Tests only, no production code moved, so
    `make verify-lean` was not run.
  - **2d-1 review F9, torn snapshot:**
    `a_snapshot_is_never_torn_by_a_concurrent_apply` builds snapshots
    while another thread applies one event per index. Every snapshot's
    event count must equal its `last_log_id` index.
    - `2d1-F9-meta-after-serialize` reads the meta in a second lock after
      serializing. It is killed in 6 of 6 runs.
    - **Survives, recorded:** the meta read in a second lock acquisition
      straight after the first. The window between the two is
      nanoseconds, and the builder re-takes the lock before the applier is
      scheduled. 6 of 6 runs passed. A black-box test cannot catch it;
      only the single guard in `build_snapshot`, and review, do.
  - **2d-3b untested log branches, now tested:**
    - `records_lost_at_shutdown_are_logged_with_their_count`: three records
      against a leaderless group, then the runtime is dropped; asserts
      `lost=3`.
    - `a_refused_substitute_is_logged_and_does_not_block`: a leader that
      refuses every forward, so both records and both substitutes are
      refused. Asserts two "substitute record was not committed" lines,
      and that the committer drains.
    - Mutants `2d3b-shutdown-loss-logged` and
      `2d3b-substitute-failure-logged` are killed.
  - **S3c review F4, windows never pruned, re-assessed and not built:**
    - **Departed origins can no longer accumulate.** Membership is fixed
      at first boot. A restart that changes ids or addresses is refused in
      production (#488). In production one voter binds one fabric id, so
      at most |voters| origins exist. In dev and test it is at most two
      per voter (host and host:port, 2d-3c).
    - **Still open: size per live voter.** Up to `MAX_INCARNATIONS`
      (4) × `ORIGIN_WINDOW` (32 768) sequence numbers, roughly 1.8 MB of
      snapshot JSON when every window is full. At 100 voters that is about
      180 MB per snapshot.
    - **Option, not taken:** keep fewer incarnation windows. A dead
      incarnation cannot retry, so its window guards only a duplicate it
      sent before it died.
    - That trade (window size against duplicate safety) changes I-A1's
      idempotency margin. It goes to an architect decision; recorded, no
      D-number yet.
- **I-A1 regression found and fixed, 2026-12-21 (branch
  `parity/audit-a1-kernel`):** for about a day the kernel behind an
  ENFORCED verdict was off the shipped path.
  - **Lemma:** I-A1, ENFORCED. No kernel or bridge moved, only a new
    caller, so `make verify-lean` was not run.
  - **Found by:** re-reading the I-A1 obligation row after D29a closed. It
    still named `store.rs::append` and the in-memory log.
  - **What happened:**
    - From 2d-3c (#486) the server commits audit records through the
      replicated state machine. `AuditSmInner::apply_command` computed
      `tip + 1` itself and never called `next_audit_sequence`.
    - So the verified kernel was off the shipped path, and a tip at
      `u64::MAX` overflowed (a panic in debug builds).
    - `verification/mutants/I-A1.patch` still mutated `AuditLog::append`,
      which the server no longer runs. Re-run 2026-12-21 on a rebuilt
      server: the `@lemma:I-A1` scenario passed, so the mutant survived.
    - The verdict stayed ENFORCED, and every gate stayed green.
  - **Fixed:** the state machine now takes each sequence from the kernel.
    - Test `the_state_machine_takes_its_sequence_from_the_kernel` failed
      first with "attempt to add with overflow".
    - Mutant `I-A1-state-machine` (unit) is killed.
    - `I-A1.patch` is regenerated on the state machine, and the scenario
      kills it.
    - The enforcement-map row names the live caller, and records the
      regression and the quorum-durability conjunct, which is now built
      but unbridged.
  - **Checked alongside:** the replicated query path filters through
    `in_query_scope`, which wraps `include_in_tenant_export` and
    `visible_in_cluster_admin_view`. Only the sequence kernel had been
    bypassed. **Corrected by the review, below:** I-A2's evidence was
    stale in the same way, though its kernel was not bypassed.
  - **Gate gap, owed:** `lemma-obligations` checks that a row's mutant
    applies. It does not check that the mutant touches the path the server
    runs. A path switch keeps every ENFORCED row green while its mutant
    mutates dead code.
    - The check that would have caught this: re-run each ENFORCED row's
      mutant against its scenario whenever a row's cited caller stops
      being the live one.
    - That is a Tier 2 cost, so not every commit can run it. Recorded for
      an architect decision.
  - **Process fix:** the BDD mutant helper diffed against HEAD, so a
    patch made with uncommitted changes in the file carried those changes
    too. It now diffs against the file as it was before the mutation. The
    2d-4 patches were made with those files unchanged and apply cleanly.
  - **Adversary review:** the I-A1 fix holds.
    - The state machine is the only path that assigns sequences.
    - Reusing the tip at `u64::MAX` keeps the log append-only and breaks
      no consumer.
    - Both mutants apply and test what they claim.
    - **High, fixed: I-A2 had the same defect.** Its kernel still decided
      on the live path (`AuditSmInner::query` filters through
      `in_query_scope`). But `I-A2.patch` mutated `AuditLog::query`, and
      re-run on a rebuilt server it survived the `@lemma:I-A2` scenario
      (1 passed).
      - The patch is regenerated on `AuditSmInner::query` (every shard
        read, scope ignored), and the scenario kills it (1 failed).
      - The row's caller citations are corrected.
    - **Low, fixed:** the I-A1 row now says the quorum-durability conjunct
      holds for the immediate class only. A background `append` returns
      before its commit, and records queued at shutdown are lost (D40).
      The row no longer lists `store.rs::append`, which the server does
      not run, and the scenario name is now exact.
    - **Low, owed:** stale line citations and "in-memory `AuditLog`" prose
      in the I-A6, I-T4c, I-D2, I-N6 and I-NG23 rows. Their emission is
      live, since they call `AuditOps` on the `ReplicatedAudit` trait
      object, and their mutants mutate the call sites.
    - **Info, recorded:**
      - Installing a snapshot takes shards and tips wholesale, unchecked,
        so a corrupt or foreign snapshot is the only realistic way to a
        saturated tip.
      - `I-A1-state-machine` is killed only at the saturation edge; below
        it `tip + 1` equals the kernel.
- **I-A1 review's Low finding fixed, 2026-12-21 (branch
  `parity/audit-row-citations`):** the I-A6, I-T4c, I-D2, I-N6 and
  I-NG23 obligation rows cited lines that had moved.
  - Each citation was re-located by grepping for the emission it names.
  - "in-memory `AuditLog`" now reads "the replicated audit log".
  - The I-N6 row described the drain's old order (record after the
    commit). It now gives the D29a-ii order: `: requested` committed
    before the proposal, then the outcome.
  - **Verdicts unchanged.** Each emission is live, since all five call
    `AuditOps` on the `ReplicatedAudit` trait object, and each row's
    mutant still applies.
  - Docs only, so `make verify-lean` was not run.
- **ControlService audit, architect verdict (2026-12-21, read-only
  pass):** I-A7's policy-change class on `ControlService`.
  - **Governing rule:**
    - D29d(d) governs ControlService, not ADR-057 §2b. §2b returns a
      descriptor with the result, so the record lands after the effect.
      `theorem.md` §4 (A) owes the policy and access classes "at once",
      and (A) "holds at all times".
    - That text dates from 2026-12-15 (`09bbbe8c`); §2b is from
      2026-12-13. Specs win over ADRs, so this is an architect default,
      not an owner stop.
    - §2b also cannot be followed literally. The tonic trait fixes each
      handler's return type, so a descriptor could travel only by a side
      channel, which §2b.1 forbids.
    - **Owed:** a marked ADR-057 rev-4 amendment to §2b, bundled with the
      R1 escalation. The analyst's G43a sentence ("before the effect")
      for `theorem.md`.
  - **Design (default):**
    - Seam in `kiseki-control`: a `#[must_use]` action enum plus an
      injected async `ControlAuditRecorder` trait. This follows the D28e
      `RetentionHoldRegistry` precedent, so `kiseki-control` takes no
      dependency on `kiseki-audit`.
    - Ordering: commit `requested` before the effect, and refuse with
      UNAVAILABLE if it fails. Then the effect, then the outcome; an
      outcome failure is logged.
    - One consumer in `kiseki-server` maps each action to `PolicyChange`
      over `append_committed`. Org-scoped holds are tenant-attributed.
    - The recorder is a required constructor argument (§3), not a tower
      interceptor: an interceptor sees requests, not decisions.
  - **First slice:** `set_retention_hold` and `release_retention_hold`,
    the only handlers with a durable effect (control-plane Raft).
  - **Out of scope, each a finding:**
    - `set_quota` and `set_compliance_tags` answer OK and store nothing
      (`control_service.rs` ~394, ~398–417). They are defects; the
      architect recommends UNIMPLEMENTED, per the D26a-iii 501 precedent.
      **Owner.**
    - The access request/approve/deny handlers use a per-process map that
      gates nothing. Recording them would be a sham; they wait on durable
      grant state.
    - `set_maintenance_mode` has no data-path effect. `register_peer` is
      in memory, and federation is unbuilt.
    - `create_*` writes in-memory stores. The real shard-map update is
      `ControlCommand::CreateNamespace` in `kiseki-server`, which can use
      `storage_admin`'s `audited` directly.
    - `maintenance.rs`'s `MaintenanceAuditEvent` descriptor has no caller
      at all. ADR-057's cited test caller is stale.
  - **Open:**
    - The analyst should confirm that a retention hold is a "policy
      change" (`ubiquitous-language.md:44` says it is policy-driven).
    - How a namespace-scoped hold maps to a tenant. Interim: record it
      system-scoped, with the namespace in the description.
    - Whether an authz denial on ControlService counts as an I-A7
      "policy-enforcement denial". Analyst; it is tied to the D32b
      limiter question.
    - Side notes, unchecked: `audited` runs the effect when no store is
      wired (§3?). `release_retention_hold` falls back to a process-local
      store where `set` refuses.
- **Flake fixed: `committer_spawn_incorporates_intent_into_the_log`
  (2026-12-21, branch `parity/flake-committer-spawn`).**
  - Two assumptions made it load-sensitive:
    - a blind 4 s sleep for the election;
    - that the seed, n1, won it.
  - It now polls for an elected leader (the #242 pattern, up to 120 s)
    and loads the intents into that leader's store. The incorporation
    poll is a 60 s deadline instead of 240 × 25 ms.
  - **Runs:** 4 of 4 alone, then 3 of 3 with one CPU-spinning process per
    core. Whether those processes overlapped the test runs was not
    measured.
  - Test only; no lemma moves. The other recorded flake,
    `rotation_spreads_topup_load_across_peers`, is still owed.
- **I-A7, retention holds recorded (2026-12-21, branch
  `parity/audit-a7-holds`):** the architect's first ControlService slice.
  - **Lemma:** I-A7, still UNBUILT, because other classes remain. No
    kernel or bridge moved, so `make verify-lean` was not run.
  - **Seam (`kiseki-control/src/control_audit.rs`):**
    - a `#[must_use]` `ControlAuditAction` (`SetRetentionHold`,
      `ReleaseRetentionHold`);
    - `AuditPhase`;
    - an injected `ControlAuditRecorder`;
    - `audited`, which commits `Requested`, refuses with UNAVAILABLE if
      that fails, runs the effect, then commits the outcome.
    - `kiseki-control` takes no new dependency.
  - **Handlers:**
    - `set_retention_hold`, and `release_retention_hold` when a registry
      is wired, run the registry call inside `audited`.
    - With a registry but no recorder, both refuse with
      FAILED_PRECONDITION (ADR-057 §3).
    - The actor is `AuthenticatedIdentity`, or "unauthenticated (no TLS)".
  - **Consumer (`kiseki-server/src/control_audit.rs`):**
    - one exhaustive `match` maps each action to `PolicyChange` over
      `append_committed`;
    - an org-scoped hold carries `tenant_id`; a namespace-scoped hold is
      system-scoped with the namespace named;
    - it is wired in `runtime.rs` over the replicated audit log.
  - **Tests, all red first:** `hold_audit_tests`:
    - `a_retention_hold_is_recorded_before_and_after` (exact interleaving
      of audit and effect);
    - `..._cannot_record_is_not_set_or_released`;
    - `a_refused_retention_hold_is_recorded_as_refused`;
    - `..._without_an_audit_recorder_is_refused`.
    - Server tests: `an_org_hold_is_a_policy_change_in_the_tenant_trail`
      and `a_refused_commit_is_an_error`.
    - The D28e test was given a no-op recorder.
  - **Mutants:**
    - `I-A7-hold-route-a` (refused request ignored): killed.
    - `I-A7-hold-recorded` (org hold not tenant-attributed): killed.
  - **Wiring mutant:** `I-A7-hold-wired` (no recorder wired in
    `runtime.rs`) is killed by the I-C2b scenario "No node reclaims a
    deleted chunk while a retention hold is in force". Without a recorder
    the hold is refused (1 failed). That shows the runtime wiring is live.
  - **Found by the full BDD, fixed in the harness:** both hold-forwarding
    scenarios failed.
    - "On an mTLS cluster a follower forwards retention holds…" and "With
      management listeners…" ended with UNAVAILABLE, "audit log
      unavailable".
    - Server log: `ForwardAuditEvent: fabric id "node-2" names no raft
      voter`.
    - Cause: the harness's mTLS certificates named `node-N`, while every
      Raft voter was `127.0.0.1:<port>`. `bind_fabric_identity` could
      bind no certificate to a voter, so the audit leader refused every
      forwarded record on an mTLS harness cluster.
    - Until holds were audited, no mTLS scenario forwarded an audit
      record, so nothing showed it. 2d-4 runs plaintext.
    - Production is unaffected as designed: there certificates and voters
      both name FQDNs (D32a).
    - **Fix (harness only):**
      - an mTLS cluster without a wire tap puts node N's Raft listener and
        peer entry at `127.0.0.N`;
      - its certificate carries fabric id `127.0.0.N` and that IP SAN,
        which dev and test admit (D32a);
      - `own_raft_host` makes a node listen where its peers dial;
      - the I-Auth1 raft probe dials `raft_host(1)`.
      - A tapped cluster keeps 127.0.0.1, because the tap's forwarders
        listen there, so it still cannot forward audit records. That is
        recorded, not fixed.
    - **Runs after the fix:**
      - the 3 scenarios named "mTLS": pass;
      - the authentication feature: 8 of 8;
      - both hold-forwarding scenarios: 2 of 2.
    - **Other failures in that full run (407 of 412 passed):** three
      known flakes, each seen before:
      - drained-node learners (`multi-node-raft.feature:710`);
      - write latency SLO;
      - multi-shard namespace leaders.
  - **Adversary review of the hold slice (2026-12-21):** verdict was "no
    escalation".
    - **Confirmed by the review:**
      - ControlService set and release commit `requested` first, exactly
        once.
      - Follower forwarding records once, on the receiving node.
      - Both listeners set `AuthenticatedIdentity`.
      - The harness change makes no test vacuous: the I-Auth1 probe still
        dials 127.0.0.1 for node 1.
    - **The review's "the architect verdict does not exist" was
      branch-relative.** The verdict is on `main` in `5800fe18` (#493).
      This branch predated that merge, and `main` is now merged in.
    - **Fixed:**
      - **F2:** a registry error is recorded as `failed, outcome
        unconfirmed: …`, not `refused`. The registry also errs when a
        committed change was not confirmed on every voter in time.
      - **F3:** a release now carries the hold's scope.
        - `RetentionHoldRegistry::hold_scope` was added, read from the
          applied control-plane state through
          `OpenRaftControlStore::retention_hold_scope`.
        - An org hold's release therefore lands in the tenant trail that
          its set did.
        - A lagging follower may not know the scope; the release is then
          system-scoped.
      - **F4:** new tests:
        - `each_hold_action_is_described` (server);
        - `a_refused_release_is_recorded_as_refused`;
        - `an_unrecorded_outcome_does_not_fail_an_applied_hold`.
        - New mutants, all killed: `I-A7-hold-release-scope`,
          `I-A7-hold-release-type` and `I-A7-hold-outcome-swallowed`. They
          cover the reviewer's survivors MA and S1–S3.
      - **Doc drift:** `raft_host` no longer takes over `mtls_certs`'s doc
        comment and `#[must_use]`. The feature comment names the new
        fabric id.
    - **Recorded, not fixed:**
      - **F1 (medium, security; architect):** `SubmitControlCommand`
        commits `SetRetentionHold`/`ReleaseRetentionHold` with no record.
        It admits any fabric certificate, and any caller without TLS. A
        node certificate can therefore release a litigation hold
        unrecorded. This is the same path as the split review's item 3.
        - Options: refuse hold variants on that RPC except from the
          forwarding path, or record at the leader's apply.
        - The I-A7 row now says so.
      - **W2:** no test reads a hold record back from the replicated log.
        `I-A7-hold-wired` shows only that some recorder is wired. Owed: a
        BDD step that reads the `PolicyChange` record through
        `/admin/audit/query`.
      - **Harness coverage:** harness fabric ids are now IPs, admitted in
        `test` only.
        - No scenario exercises FQDN binding, or a valid fabric
          certificate that names no voter.
        - "Production is unaffected" is reasoned, not run: e2e has not
          run since 2026-05-05.
      - **Low:**
        - the no-registry release fallback is unaudited but cannot change
          state;
        - a cluster-admin certificate without a CN is recorded as `CN=`.
- **`SubmitControlCommand` audit bypass, architect verdict
  (2026-12-21):** split review item 3 and hold review F1.
  - **Inventory:**
    - The RPC has three callers, all forwards:
      - `ControlRaftHoldRegistry::forward`, for the two hold commands;
      - `StorageAdminGrpc::submit_control`, for `RecordSplit`;
      - `StorageAdminGrpc::submit_control`, for `RecordMerge`, which is
        unreachable while merge is refused.
    - 9 of the 12 `ControlCommand` variants are never forwarded. They are
      proposed locally by the node that decides them.
    - `SetPlacementPolicy`, `SetWorkloadParams` and `RetireShard` have no
      production producer at all.
    - Correction to the split review: `CreateNamespace` (`runtime.rs:718`,
      `POST /admin/topology/namespaces`) submits locally, not through this
      RPC. It is a separate unaudited map update.
  - **Design (architect default, except for the owner line below):**
    1. An exhaustive allowlist (built here).
    2. Production refuses a plaintext call, as for `ForwardAuditEvent`.
    3. Bind the caller's certificate to one voter. For `RecordSplit`,
       require `new_leader` to be that voter.
    4. The leader commits a relay record, "node N committed C, claiming
       admin A", through `audited` before proposing. This is a different
       fact from the follower's admin record, not a duplicate.
    - Rejected:
      - a proof-of-record: a compromised node can write its own record;
      - recording at apply: that is every node, after the effect, so not
        route (a).
      - Narrowing the threat model would be a spec amendment. F1
        (`theorem.md:70`) excludes Byzantine nodes only on consensus
        paths; A-E4 and I-K22 already treat node credentials as
        constrained principals.
    - Not closed by any RPC fix: a compromised node that is the
      control-plane leader proposing directly.
  - **Split forwarding under mTLS (split review item 2) is confirmed from
    code, not run.** The forward presents the node's fabric certificate to
    `SplitShard`, which `authorize` sends to `admin_role` and refuses. The
    fix is the same relay pattern on `SplitShard`, admitted only with
    `x-kiseki-admin-forwarded`, or dropping the forward. Owed with
    steps 2–4.
  - **Owner (D41, recommendation yes):** is a node credential acting
    outside its forwarding role inside A-E4 for clause (A), with F1
    covering only node crash behaviour? If yes, steps 2–4 are architect
    default, with an ADR-025 amendment: its 2026-12-15 plaintext-posture
    line gives way to a production refusal.
- **Step 1 built: the `SubmitControlCommand` allowlist (2026-12-21,
  branch `parity/submit-control-allowlist`).**
  - `forwardable(cmd, MERGE_COPY_AND_RETIRE_WIRED)` is an exhaustive
    match with no `_` arm. It admits `RecordSplit`, `SetRetentionHold`
    and `ReleaseRetentionHold`, and `RecordMerge` only once merge is
    wired. Everything else is PERMISSION_DENIED.
  - Decode and the allowlist now run before the control-plane check, so
    they are testable without one.
  - Closes, for a node certificate or a plaintext caller: `RecordMerge`
    around `MergeShards`' refusal, `SetNodeEvicted` (terminal),
    `SetClusterProfile`, and the rest. Unrecorded forwarded holds and
    splits remain until steps 2–4.
  - **Tests (red first against an admit-all stub):**
    `submit_control_command_refuses_unforwardable_commands` and
    `only_forwarded_commands_are_forwardable`. The existing no-control-
    plane test now sends a valid forwarded command.
  - **Mutants, all killed:**
    - `F1-allowlist-admits-all`;
    - `F1-allowlist-merge`;
    - `F1-allowlist-unchecked`.
  - **BDD:** the forwarding paths still pass. Scenarios named
    "SplitShard": 5 of 5. Scenarios named "retention hold": 4 of 4.
  - The lemma does not move: I-A7 stays UNBUILT.
  - **Adversary review of the allowlist (2026-12-21):** sound, no
    escalation.
    - No legitimate path breaks. The RPC's only production senders are
      the hold registry's forward and `submit_control` (split, plus the
      unreachable merge). Every other producer submits locally.
    - The classification matches every producer.
    - There is no decode bypass: the command is externally tagged, there
      is no serde alias, and the classified value is the one submitted.
    - No BDD scenario sends a refused command.
    - **Fixed (medium):** the tests pinned only 5 of the 12 variants. The
      reviewer's mutants survived: `CreateNamespace` admitted, and a
      forwarded `RecordSplit` or `SetRetentionHold` refused.
      - The sync test is now `every_command_is_classified_for_forwarding`,
        one row per variant with merge both unwired and wired, and a
        length check of 12.
      - Added `submit_control_command_with_a_malformed_command_is_invalid`.
      - Mutants `F1-allowlist-createns`, `-split-refused` and
        `-sethold-refused`: all killed.
    - **Recorded:**
      - A fabric certificate, or a plaintext caller, can still commit
        `RecordSplit` with arbitrary fields, or release any hold. That
        bypasses ControlService authorization and the I-A7 record, and is
        steps 2–4 (D41).
      - `submit_control` retries every forwarded error for 15 s,
        including this PERMISSION_DENIED. Low: only a mixed-version merge
        flag could hit it.
      - Out of scope: on a follower, `UpsertNodeInventory` at boot gets
        `ForwardToLeader` and has no forward path. This predates the
        allowlist.
- **Flake hardened, not confirmed fixed:
  `rotation_spreads_topup_load_across_peers` (2026-12-21, branch
  `parity/flake-topup-rotation`).**
  - The test checks that sequential flushes rotate top-ups evenly
    (`[4, 4, 4]` over three healthy peers). Its top-up timeout was
    500 ms.
  - Suspected cause: under load a top-up times out but still lands, so
    the fallback candidate takes a second copy.
  - The timeout is now 10 s. Every peer is healthy, so the timeout is not
    what the test checks. The doc comment's "2 intents on each" was wrong
    against its own `[4, 4, 4]` assertion, and is corrected.
  - **Not reproduced:** the old 500 ms version passed 10 of 10 with
    2 × nproc CPU-spinning processes running, and so did the new one. The
    cause is unconfirmed; if it recurs on `main`, it is something else.
  - Test only; no lemma moves.
- **I-A7 hold records read back end to end (2026-12-21, branch
  `parity/a7-hold-bdd`):** closes the hold review's W2, which noted that
  the hold records were checked only in unit tests.
  - The mTLS hold-forwarding scenario (`multi-node-raft.feature`) is now
    tagged `@lemma:I-A7` and gains a step: every node's audit log holds
    exactly four records for the hold. In order, they are the placement
    `requested` and `applied`, then the release `requested` and
    `applied`. Each record is a `PolicyChange`, and its actor is the
    admin certificate's `CN=` identity.
  - That is the first run-time evidence that the follower's records reach
    every replica through the voter-bound forward under mTLS.
  - Passed on its first run (1 of 1).
  - **Mutant:** `I-A7-hold-bdd-requested-dropped` stops the server
    committing the `requested` record. KILLED: the scenario fails.
  - I-A7 stays UNBUILT. The other policy-change paths (D29c keyserver,
    §2b rev 4) and the split slice (#492, held) remain.
- **Owner decisions (2026-12-21).**
  - **D41 = yes.** A node (fabric) credential acting outside its
    forwarding role is inside A-E4 for clause (A). F1 covers only a node's
    crash behaviour. Consequences, architect default from here:
    - `SubmitControlCommand` steps 2–4: production refuses a plaintext
      call; the certificate is bound to one voter, and for `RecordSplit`
      `new_leader` must be that voter; the leader commits a relay record
      before proposing.
    - The same relay pattern on `SplitShard` for split forwarding under
      mTLS.
    - A marked ADR-025 amendment: its 2026-12-15 plaintext-posture line
      gives way to a production refusal.
  - **ADR-057 §2b rev 4 and G43a: approved.**
    - ControlService records "requested" before the effect and the
      outcome after (D29d(d)), not through §2b's descriptor.
    - I-A5, I-L4 and `theorem.md:320` are reworded to tie GC to audit
      *capture*, not export, as `I_prune` already says. The "before the
      effect" sentence goes into `theorem.md` after :300.
    - Spec edits owed next, through the analyst role.
  - **`set_quota` and `set_compliance_tags` return UNIMPLEMENTED** until
    built, following the D26a-iii 501 precedent.
  - **D40: the audit queue stays unbounded.** Repeated auth failures are
    coalesced per peer at the emitter. A bound is added only if a
    measured flood shows the need.
  - **D29d-c was already decided** (2026-12-20, ADR-009 amended: one
    group, a logical stream per tenant). It resurfaced only because two
    older lines in this file still said "owed"; both are annotated now.
    The owner asked for a deeper check that nothing conflicts. Checked
    against I-A1 to I-A7, `theorem.md` §4 (A) and ADR-009's own text:
    - I-A1's "system-wide" log and I-A6's "cluster audit shard" read as
      the group and its untenanted stream.
    - I-A2's tenant VLAN delivery is met by the tenant management
      endpoint (D38a/D38b).
    - I-A4/I-A5's per-shard capture watermark is kept per stream.
    - The theorem is neutral on physical layout.
    - **No conflict.** The decision stands.
  - **ADR-057 R1 rev 4: owner asked what blocks I-A4.** Findings, from
    code:
    - **No decision blocks it.** It is unbuilt work.
    - The `RecordSplit` entry lives in the control-plane log, not a shard
      delta log. That group uses `KisekiRaftConfig::default_config()`,
      which snapshots every 4,000 entries
      (`kiseki-raft/src/config.rs:42`), and openraft then purges the log
      behind the snapshot. The shard map keeps the resulting topology,
      but who split which shard, and when, leaves with the entry. Today
      no split older than a few thousand control commands has any
      record.
    - Building I-A4 for route (c) needs three things:
      1. a reader that captures topology entries from the control-plane
         log into 𝒜 (today `kiseki-audit` is push-only, so there is no
         capture position to register; enforcement-map I-A4 row);
      2. a way to hold openraft's purge behind that capture position,
         which openraft does not expose as a consumer hook;
      3. the same gate on shard retirement (ADR-034).
    - **Route (a) at request (#492) removes the need.** `theorem.md`
      :327–331 requires 𝒜 to hold a record before an entry that is some
      event's *only* record leaves its log. With the split recorded
      before it is proposed, the log entry is never the only record. So
      #492 is a complete answer for splits, not an interim one. I-A4
      remains for any entry with no request-time record. Among the
      topology producers that is `RecordMerge` (unreachable today) and
      `CreateNamespace` (`runtime.rs:718`, the map-update class; it
      submits locally with no record). Both need the same route-(a)
      wrapper.
    - Recommendation to the owner: R1 rev 4 = route (a) for every
      topology change.
- **`SetQuota` and `SetComplianceTags` return UNIMPLEMENTED (2026-12-21,
  owner decision; branch `parity/control-noop-unimplemented`).**
  - Before: each validated its scope and answered OK while storing
    nothing (`control_service.rs`), so an admin could believe a quota or
    compliance tag was in force.
  - Now: the admin check runs first, as before, then UNIMPLEMENTED with
    "nothing was changed". This follows the D26a-iii 501 precedent.
  - No caller in code, tests, BDD or e2e depended on the OK (checked with
    `git grep`).
  - `docs/api/grpc.md` notes that quotas and tags are set at creation.
  - **Test (red against the old handler, which answered NotFound for
    the test's org):**
    `quota_and_compliance_tags_are_unimplemented_not_silently_ok`.
  - **Mutants, all killed:** `policy-noop-quota-ok`,
    `policy-noop-tags-ok`, `policy-noop-unauthorized`.
  - No lemma moves. Storing quotas and tags after creation is unbuilt.
- **D41 steps 2 and 3 built: `SubmitControlCommand` binds its caller
  (2026-12-21, branch `parity/d41-control-binding`).**
  - `admit_control_forward(fabric_id, production, voters, self_id, cmd)`,
    a pure rule:
    - production refuses a plaintext call;
    - dev and test admit plaintext unbound, as before;
    - a certificate's unique fabric id must bind to exactly one current
      control-plane voter (`bind_fabric_identity`, D32a), and that voter
      may not be the leader itself;
    - a `RecordSplit` must name the caller as `new_leader`. The source
      leader forwards with `new_leader = self_node_id`
      (`storage_admin.rs` `split_shard`).
  - **The handler:**
    - A TLS connection without a client certificate, or with no unique
      fabric id, is refused. This replaces `admit_fabric_caller`, which
      accepted any fabric SAN, unbound.
    - Admission runs before the control-plane lookup, against the
      voters from the new `OpenRaftControlStore::voters()`.
    - The runtime sets `with_production_profile(audit_production)`.
  - **ADR-025:** marked amendment under its 2026-12-15
    `SubmitControlCommand` amendment, mirror synced.
  - **Tests:**
    - `a_forwarded_control_command_is_bound_to_one_other_voter`, red
      against an admit-all stub.
    - `plaintext_submit_control_command_refused_in_production`, at the
      handler.
  - **Mutants, all killed:** `D41-plaintext-in-production`,
    `D41-self-bound`, `D41-split-any-leader`, `D41-unbound-voter`,
    `D41-handler-unadmitted`.
  - **Gap:** the handler's certificate path has no unit test.
    `D41-handler-unadmitted` is killed only by the production plaintext
    test. A handler that ignored the certificate under dev TLS would pass
    every unit test, and the mTLS BDD exercises only admitted callers.
  - **BDD, forwarding still works under mTLS:** "retention hold" 4 of 4,
    "SplitShard" 5 of 5, "mTLS" 3 of 3.
  - **Still owed (D41 step 4):** the leader's relay record before
    proposing, which needs a new `on_behalf_of` field; and the relay
    pattern on `SplitShard` for split forwarding under mTLS.
  - I-A7 stays UNBUILT.
  - **Adversary review of D41 and UNIMPLEMENTED (2026-12-21):** no
    legitimate forward is refused, and the binding has no bypass.
    - In production every forwarder binds to its own voter:
      `own_binding_verdict` refuses to start a node whose certificate
      does not. Every peer is a voter; there is no production
      `add_learner`.
    - Production plaintext was already unreachable: a multi-node
      production node without TLS refuses to start
      (`audit_transport_verdict`). The refusal is defence in depth.
    - **Fixed (medium):** a mutant treating every TLS caller as plaintext
      survived every test. New test
      `submit_control_command_binds_the_certificate_not_the_connection`
      (in `audit_forward.rs` `transport_tests`, real mTLS, dev profile,
      no voters) checks that certificates with one, two or no fabric ids
      are each PERMISSION_DENIED.
      - Mutant `D41-tls-as-plaintext`: KILLED.
      - The five earlier D41 mutants were re-run: all KILLED.
      - The handler certificate-path gap is closed.
    - **Recorded (medium), split payload:** a bound voter can still name
      itself `new_leader` for a shard it does not lead, with any midpoint
      or members. `RecordSplit` apply does not check the midpoint. This
      is added to the ADR-025 amendment as owed, with an architect
      default: the leader checks the midpoint against the source range,
      and that `new_members` include `new_leader`.
    - **Fixed (low):** `docs/api/grpc.md` claimed tags could be set on
      workloads. Workloads take only a quota, and no RPC sets a
      namespace's tags.
    - **Recorded (low):**
      - `hold_registry::forward` rewraps a binding refusal as
        UNAVAILABLE "may already be in force… retry". That text is false
        for a refusal.
      - `docker-compose.3node-tls.yml` shares one certificate carrying
        three fabric ids, so every forward there is now refused. That rig
        is in no Makefile, CI or conftest, and `ForwardAuditEvent`
        already had the same problem.
      - Stale presentations of quota and tags as settable: ADR-025's
        tuning table, `api-contracts.md:174`, `docs/admin/monitoring.md`
        "quota changed", and `control-plane.feature` "tenant admin
        updates a quota", which runs an empty step and so witnesses
        itself.
      - Dropping `with_production_profile` from the runtime survives
        (low: production plaintext is unreachable), and `voters()` has
        no unit test.
- **D41 split-payload check built (2026-12-21, branch
  `parity/d41-split-payload`):** closes the D41 review's medium residual.
  - `split_payload_admitted(map, source, new, midpoint, new_leader,
    members)` is a pure rule, called by `SubmitControlCommand` on the
    leader for every `RecordSplit`, against
    `ControlStateMachine::namespace` (its `dead_code` allow is removed).
  - It refuses a midpoint not strictly inside the source shard's range,
    and non-empty members that omit the new leader. Empty means every
    node.
  - It admits unchanged the cases apply treats as no-ops:
    - an unknown namespace or source shard;
    - a new shard id already in the map, i.e. a retried forward whose
      first attempt committed.
  - **Tests:**
    - `a_forwarded_split_must_fit_the_leaders_map`, red against a stub.
    - `submit_control_command_refuses_a_split_outside_the_source_range`:
      the handler against a live single-node control store. A refused
      split leaves the map unchanged; an in-range one commits.
  - **Mutants, all killed:**
    - `D41-split-midpoint-unchecked`, `-midpoint-inclusive`,
      `-members-unchecked`;
    - `-retry-refused`, `-handler-unchecked`.
  - **BDD:** every scenario whose name contains "plit" passes, 20 of 20.
    Not established: how many of them forward `RecordSplit` rather than
    submit it locally on the control leader.
  - **Still open, in the ADR-025 amendment:** a bound voter can split a
    shard it does not lead, at an in-range midpoint, because the map's
    `leader_node` is best-effort.
  - **Adversary review: the residual is NOT closed (2026-12-21).** PR
    #499 is a draft and held. The entry above overstated it in two ways.
    - **F1 (high), the "no-op" premise is false.** Apply's *map* step is
      a no-op for an unknown namespace, an unknown source, or an existing
      new shard id. But every applied command still reaches
      `dispatch_hook` (`state_machine.rs:800-818`, `store.rs:1046`),
      which runs `set_shard_voters(new_shard_id, new_members)` and
      `create_shard_idempotent`. The members check sits after the
      shortcuts, so it is skipped too. The reviewer's probe:
      - `new_shard_id` = an existing shard overwrites that shard's voter
        record on every node;
      - an unknown namespace plus a real source creates unlimited
        per-shard Raft groups.
      - This predates #499, which left it open while calling it harmless.
    - **F2 (high, pre-existing), production splits name no namespace.**
      `split_shard` always sends `namespace_id = bootstrap_namespace`,
      which the runtime sets to `OrgId(1)`. No namespace with that id is
      ever created (system namespaces are not seeded, `runtime.rs:1451`).
      So the check never sees a map, and **a split never updates any real
      namespace's shard map**. The "20 of 20" BDD figure is no evidence
      for the check: those scenarios split the bootstrap shard.
    - **F3 (medium, latent):** after a half-failed split (map committed,
      log store rolled back; atomicity is #338), a retry recomputes the
      same midpoint. With a real map it would be refused when forwarded
      but commit a degenerate `[mid, mid)` shard when local.
    - **F4 (medium-low):** the check reads applied state before
      proposing, so two concurrent forwarded splits of one source both
      pass. Not reproduced.
    - **Architect question (taken next):**
      - how a split names its namespace (`SplitShard` has no namespace
        input, and the log store does not map shard to namespace);
      - whether the rule moves into `apply_command`, refusing
        deterministically and not dispatching the hook. That would cover
        F1, F3, F4 and the local path.
      - Splits of map-less shards (the bootstrap shard) must keep working.
- **Architect verdict, D41 split payload (2026-12-21):** answers the
  review above. Architect default; no owner decision is needed, because
  no Confirmed invariants conflict and no ADR changes in substance.
  - **Namespace:** apply resolves the owner of `source_shard_id` across
    all maps, counting matches so `HashMap` order cannot matter: mapped,
    unmapped, unknown or ambiguous. `namespace_id` is a checked claim;
    a mismatch is rejected. `split_shard` fills it from the same function
    instead of `bootstrap_namespace`.
  - **Replay change, recorded:** old `RecordSplit` entries naming
    `OrgId(1)` are rejected on replay. Dev clusters with old logs must be
    wiped; there are no production installs.
  - **The rule lives in `apply_command`,** as a pure
    `ControlState::split_verdict`. #499's handler pre-check is removed.
    Admission keeps `new_leader == caller`.
  - **Order of checks.** The first failure decides:
    1. source unknown or ambiguous, or the namespace does not match;
    2. `new_shard_id` exists: an exact retry (same `range_start`, leader
       and members) answers `SplitRecorded` with no change and no hook;
       anything else is rejected;
    3. the source is retiring;
    4. the midpoint is not exactly `compute_midpoint(source range)`
       (ADR-033 §3);
    5. non-empty members omit the leader;
    6. otherwise apply the split and fire the hook.
  - **Structural:** apply returns `{response, dispatch}`. A rejected or
    duplicate command dispatches no hook. This also fixes the existing
    `PolicyRejected`, which every caller ignores today.
  - **Map-less shards:** a replicated `unmapped_shards` registry. The
    bootstrap shard is an implicit root with the full range. Its lineage
    keeps splitting; other unknown sources are refused. Spec gap
    escalated: `2026-12-21-bootstrap-shard-belongs-to-no-namespace-map.md`.
  - **Callers:**
    - a rejection becomes FAILED_PRECONDITION;
    - `submit_control` stops retrying definitive refusals, and retries
      only UNAVAILABLE, Unknown and DEADLINE_EXCEEDED;
    - `split_shard` stops before initializing a group or splitting the
      log on any refusal.
  - **Covers:**
    - F1: no hook on a rejection or a duplicate;
    - F2: the real namespace is named;
    - F3 and F4: the exact midpoint is checked against applied state on
      every replica;
    - the local path.
  - **Risk:** once a real map changes on a split, the gateway's
    `NamespaceShardMapStore` does not learn of it (`hydrate_shard_map`
    ignores `RecordSplit`).
  - **Build order (decided here):**
    - **Slice A:** the apply rule, no-dispatch, the registry, and the
      callers. Splits of *namespace-mapped* shards are refused at
      `split_shard` with an explicit FAILED_PRECONDITION until slice B.
      Today they "succeed" while leaving the map and gateway unaware, so
      refusing is the honest state.
    - **Slice B:** hydrate `RecordSplit` into `NamespaceShardMapStore`
      and lift the refusal, with the BDD (a tenant namespace split, the
      map shows two shards, a write to the upper half).
    - PR #499 becomes slice A on the same branch.
  - **Found on the way, checked:** `storage_admin.rs:1555` calls
    `compute_midpoint` "Anneal-verified", but no `.lean` file under
    `verification/` mentions a midpoint (`grep -rli midpoint`, empty).
    The comment is corrected in slice A.
  - Owed: an `error-taxonomy.md` row for a refused split (Permanent).
- **D41 slice A built (2026-12-21, branch `parity/d41-split-payload`, PR
  #499 rescoped):** the architect verdict above.
  - **`ControlState`:**
    - `owner_of` (mapped, unmapped, unknown or ambiguous, counted across
      every map);
    - an `unmapped_shards` registry, in the snapshot with
      `#[serde(default)]`;
    - an implicit bootstrap root, `BOOTSTRAP_SHARD`, shared with
      `runtime.rs`;
    - `apply_split`, with the verdict's five checks in order, refusing
      with a new `ControlResponse::SplitRejected`;
    - `apply_outcome` returns `(response, dispatch)`. The apply loop
      dispatches the hook (and gateway hydration) only when `dispatch`
      is true, so a rejected, duplicate or `PolicyRejected` command fires
      nothing.
  - **Callers:**
    - `refused_by_control_plane` turns `SplitRejected` or
      `PolicyRejected` into FAILED_PRECONDITION, in
      `SubmitControlCommand` and on `submit_control`'s local path;
    - `forward_error_is_transient` stops `submit_control` retrying
      definitive refusals;
    - `split_shard` names the owner through `split_owner`. It refuses a
      namespace-mapped source until slice B, and returns before it
      initializes a group or splits the log on any refusal.
  - **#499's handler pre-check is removed.** Its five mutant patches
    targeted that code and are deleted.
  - **Comment fixed:** `compute_midpoint` is no longer called
    "Anneal-verified".
  - **Tests:**
    - 9 in `state_machine.rs` `split_rule_tests`: 7 red against the
      legacy apply. The other 2, a valid mapped split and snapshot
      decode, pass under both.
    - `a_rejected_split_fires_no_apply_hook`: the real apply loop, a
      live store and a recording hook.
    - `split_shard_refuses_a_namespace_mapped_shard_for_now`.
    - `split_shard_stops_when_the_control_plane_refuses` (F3 end to end:
      the log store is untouched).
    - `only_transport_failures_of_a_forward_are_retried`.
    - The handler test now expects FAILED_PRECONDITION from apply.
    - The two older `record_split` tests now use the real midpoint.
  - **Mutants, all killed:**
    - `D41a-dispatch-on-rejection`, `-namespace-unchecked`,
      `-any-midpoint`, `-duplicate-dispatches`, `-owner-first-match`;
    - `-retry-refusals`, `-local-refusal-ignored`,
      `-mapped-split-allowed`, `-members-unchecked`, `-retiring-split`.
    - `I-L15.patch` was regenerated against the new call site; the
      `@lemma:I-L15` scenario still kills it.
  - **BDD:** every scenario named "plit", 20 of 20 (all split the
    bootstrap lineage).
  - **Replay change, recorded:** old `RecordSplit` entries naming
    `OrgId(1)` are now rejected on replay, so dev clusters with old logs
    must be wiped.
  - **Next, slice B:** hydrate `RecordSplit` into
    `NamespaceShardMapStore`, lift the mapped-shard refusal, and add a
    tenant-namespace split BDD. Owed: an `error-taxonomy.md` row.
- **D41 slice A: adversary review and response (2026-12-21).** The
  review confirmed F1 closed for `RecordSplit`, F4 closed, no replica
  divergence by iteration order, and the `PolicyRejected` no-dispatch a
  no-op (its hook and hydration arms do nothing). It found:
  - **F5 (Medium-High), fixed.** Apply accepted a *forwarded* split of a
    namespace-mapped shard; "refused until slice B" held only in
    `split_shard`. A snapshot-installed node would then route on the
    split map while others route on the unsplit one. Apply now refuses
    mapped sources unless `MAPPED_SPLITS_WIRED` (a code constant, `false`,
    never replicated) is set. Tests of the mapped rule turn it on per
    instance. The handler test now expects a mapped split at its true
    midpoint to be refused through `SubmitControlCommand`. Mutant
    `D41a-mapped-split-in-apply`: killed.
  - **Test gaps M1–M5, closed.** New tests: the registry through
    `build_snapshot`, `get_current_snapshot` and `install_snapshot` to a
    follower that then accepts the child split; a retry differing only in
    leader or only in members is refused; a split of a non-last shard
    keeps the map in range order. Mutants `D41a-build-snapshot-drops-registry`,
    `-current-snapshot-drops-registry`, `-install-drops-registry`,
    `-retry-ignores-leader`, `-retry-ignores-members`, `-split-unsorted`:
    all killed. M6 (`PolicyRejected` dispatches) is equivalent. M7
    (`split_shard` not checking `SplitRecorded{new}`) is not killed: apply
    always echoes the command's id, so the check is defensive and no test
    reaches its error arm.
  - **BDD:** split scenarios 20/20 again after these changes; `make` rc=0, lemma gate unchanged (9 ENFORCED, 17 WIRED, 19 UNBUILT).
  - **Retry codes.** `forward_error_is_transient` now also retries
    `Cancelled`, `Aborted` and `ResourceExhausted` (an h2 reset mid-call);
    safe because the same command is resent and an exact retry is recorded
    once. `D41a-retry-refusals` regenerated: killed.
  - **Stale doc comments** on `bootstrap_namespace` / `with_cluster_control`
    fixed.
  - **Owed, not fixed (architect calls, recorded as defaults pending):**
    - *Unbounded groups (Medium).* A bound voter can chain splits of the
      bootstrap lineage (probe: 1023 accepted in ten rounds); each creates
      a Raft group on every node. Apply does not check that the proposer
      leads the source; this is ADR-025's open residual. Default: the
      fix is that check, keyed on the replicated `leader_node`, which needs
      `leader_node` maintained on leadership change first.
    - *F3 is now a wedge, not a degenerate shard (Medium).* After a
      half-failed split the control range is narrowed but the log store's
      is not, so every later split of that shard is refused. Default: a
      completion path in `split_shard` that, on finding a committed split
      of its source in the control plane, finishes the log-store side
      instead of proposing. Owed with slice B.
    - `RecordMerge` still names `bootstrap_namespace` and does not touch
      the registry; latent while `MERGE_COPY_AND_RETIRE_WIRED = false`.
    - `rehydrate_gateway_namespaces` ignores registry shards (pre-existing).
    - A namespace reusing shard id 1 makes the root ambiguous; whether a
      production `CreateNamespace` can produce it is unchecked.
- **I-A7, first class built: shard splits are recorded (2026-12-21,
  branch `parity/audit-a7-split`).** D29a no longer blocks I-A7, so the
  A row's lower-volume classes come first.
  - **Lemma:** I-A7, still UNBUILT: one of its classes is done, and the
    row needs all of them. No kernel or bridge moved, so
    `make verify-lean` was not run.
  - **Why split first:** `SplitShard` is the admin topology RPC with a
    live effect. Corrected by review: it is not the only path. See
    `SubmitControlCommand` below.
    - There is no background split monitor (I-L6 UNBUILT), so no
      automatic split path exists to record.
    - `MergeShards` is refused outright, so a merge changes nothing.
  - **Built:** `split_shard` runs inside the existing `audited` helper,
    route (a), on the node that runs the split. Forwarding to the source
    leader works only on plaintext clusters; see the review below.
    - `SplitShard <shard> into <new>: requested` is committed before `RecordSplit`
      carries the change, so the record exists before any entry that
      could be pruned.
    - The outcome follows, naming the new shard.
    - A split the audit log cannot record is refused with UNAVAILABLE and
      is not attempted.
  - **Tests:** `a_split_is_recorded_before_and_after` and
    `a_split_the_audit_log_cannot_record_is_not_made` both failed first.
    - Mutants `I-A7-split-recorded` (the record does not name the shard)
      and `I-A7-split-route-a` (a refused request ignored) are killed.
    - A first attempt at the second mutant only failed to compile, and
      was replaced.
  - **Still unrecorded for I-A7:**
    - shard-map updates from `CreateNamespace`;
    - key lifecycle (rotation, destruction or shred, cache wipe,
      provider configuration and migration);
    - policy changes and policy-enforcement denials;
    - `ReplicationBlocked`, which has no emitter because federation is
      unbuilt.
  - **Found while choosing the item, recorded for an architect re-pass
    (no D-number yet):**
    - D30c's per-op data-plane audit (I-NG7) is incompatible with D32b.
      D32b caps a node's audit commits at 1000/s, burst 2000, and never
      drops a record.
    - The gateway has measured 27 291 NFS GETs/s on one node, so per-op
      records would queue without bound behind the limiter. That is the
      D40 backlog question at data-plane scale.
    - D30c also predates the replicated sink, which made the 2026-12-19
      memory argument moot but added the rate limit.
    - I-NG7 cannot be built against D30c as written.
  - **I-L15's mutant regenerated:** wrapping the split body re-indented
    `submit_control(cmd, "split")`, so `I-L15.patch` stopped applying.
    `lemma-obligations` failed on it, as it should. The patch was
    regenerated with the same mutation and re-run on a rebuilt server, and
    the `@lemma:I-L15` scenario kills it (1 failed). All other patches
    apply.
  - **Escalated, PR #492 held:** ADR-057 R1 (rev 3) chose route (c) for
    splits: no copy at the time, and a record before the entry is pruned.
    The split work above uses route (a). (A) admits either, but under the
    standing rule the earlier ADR wins unless the owner decides otherwise.
    - See
      `specs/escalations/2026-12-21-split-audit-at-request-vs-adr-057-r1.md`.
    - Recommendation: keep (a) as the interim and amend R1 (rev 4). Route
      (c)'s GC-time record needs I-A4, which is UNBUILT, so today no split
      is ever recorded on the ADR's route.
    - Not a rule-8 stop: work continues on items the ADR covers.
  - **Adversary review of the split slice (2026-12-21):** verdict was
    "no escalation", with medium findings for the architect.
    - **Confirmed by the review:**
      - Forwarding records once, on the executing node.
      - Early returns inside the audited block are recorded as refused.
      - No auto-split runs in production.
      - `MergeShards` is refused before any change.
      - Both tests pass, both mutants are killed, all 297 patches apply,
        and the lemma gate is unchanged.
    - **Fixed (item 9):** the records now name the new shard,
      `SplitShard <src> into <new>: requested|applied|refused`.
      - Reason: a failure after `RecordSplit` commits (initialize, or the
        rebalance) is recorded as refused although the map changed. The
        trail must name the shard that now exists.
      - `I-A7-split-recorded` was regenerated: the record omits the new
        shard. Killed.
    - **Recorded for the architect, not fixed:**
      - **Item 3: `SubmitControlCommand` is an unaudited topology path.**
        It commits any `ControlCommand` gated only by
        `admit_fabric_caller`, which is open without TLS. So a node
        certificate can commit `RecordMerge`, bypassing the `MergeShards`
        refusal. The same holds for `CreateNamespace` from the data-path
        first touch (`runtime.rs:718`) and `POST
        /admin/topology/namespaces`. The I-A7 row now says so.
      - **Item 2, pre-existing:** split forwarding calls the leader's
        `SplitShard` with the node's fabric certificate. Under mTLS
        `authorize` admits fabric certificates only for
        `SubmitControlCommand` and `ForwardAuditEvent`, so a forwarded
        split is refused. Reasoned from code, not run. Nothing carries the
        admin's identity across the forward. The HTTP split route dials
        plaintext gRPC with no client certificate.
      - **Item 8:** a client timeout (forward 20 s, web 30 s) can cancel
        the inline handler after `RecordSplit` commits. The handler can
        run up to about 45 s. That leaves a request with no outcome. A
        retry draws a fresh UUID and commits a second `RecordSplit`: an
        empty `[mid, mid)` shard. Reasoned, not run.
      - **Item 18:** the "before `RecordSplit`" ordering is untested.
        The fixture wires no `cluster_control`, so a mutant moving
        `submit_control` out of the audited block would survive. No
        `@lemma:I-A7` scenario exists.
    - **Q3, my D30c/D32b note was overstated:**
      - "Would queue without bound" is wrong for D30c as written. Its
        channel is bounded and its sender awaits, so it would cap the data
        plane near 1000 ops/s per node instead.
      - Unbounded queueing happens only through `ReplicatedAudit::append`.
      - D32b counts forwards, not records. D30c's δ_A/2 flush could
        batch, one forward per flush.
      - The tension is real only for per-record forwarding, and D32b's
        numbers are unmeasured defaults.
      - The architect re-pass stays owed, now framed as "batch per flush,
        or raise the cap".
- **Owner decision, 2026-12-21: R1 rev 4 = route (a) for every topology
  change.** The owner asked whether this adds too much administration. The
  answer given: no operator work, because the records are automatic, as for
  retention holds. Each change adds two audit records, which is negligible
  against D32b's 1000/s: topology changes are operator-initiated, and
  auto-split has no production caller. It adds one audit write of latency
  to an admin call that already waits on consensus. Consequences:
  - #492 is unheld and rebased on #499. The split body is re-wrapped in
    `audited(...)` on main's slice A code.
  - `CreateNamespace` is owed the same wrapper (next item).
  - `RecordMerge` needs it before `MERGE_COPY_AND_RETIRE_WIRED` is set.
  - With route (a) at request, I-A4 is not needed for topology history.
  - Escalation `2026-12-21-split-audit-at-request-vs-adr-057-r1.md` is
    resolved.
  - Rebase checks: `make` rc=0, lemma gate unchanged (9 ENFORCED, 17
    WIRED, 19 UNBUILT); split BDD 20/20. `I-A7-split-recorded` and
    `I-A7-split-route-a` were regenerated: killed. `I-L15` was
    regenerated: the `@lemma:I-L15` scenario still kills it.
    `D41a-mapped-split-allowed` is deleted as **equivalent** since the F5
    fix: apply refuses the mapped split even when the handler admits it,
    so the handler's refusal only saves a consensus round and an audit
    record.

### Selection rule changed: verdict flips first (owner decision, 2026-12-21)

The owner asked why the lemma gate had moved four lemmas in three days.
The gate was run against `main` at past dates:

| Date | UNBUILT | WIRED | ENFORCED |
|---|---|---|---|
| 12-16 | 32 | 12 | 1 |
| 12-17 | 28 | 16 | 1 |
| 12-18 | 27 | 9 | 9 |
| 12-19 | 23 | 13 | 9 |
| 12-20 → 12-21 | 19 | 17 | 9 |

All four moves (I-D2, I-N6, I-NG23, I-T4c) landed on 12-19. About 70 PRs
since (#430–#499) changed no safety-lemma verdict:
- about 25 built the replicated audit pipeline (D38b S1–S3f, D29a, 2d-1 to
  2d-4), a prerequisite that flipped no row;
- about 20 enforced refinement or policy rows (I-NG*, I-PN*, I-O6), which the
  45-lemma gate does not count;
- partial progress inside multi-class rows (I-A7, I-T1, I-NG7) does not show;
- D41 review findings were all fixed before moving on, including ones that
  did not block a lemma.

Item selection followed file order and fixed every review finding, and the
flat counter was never reported. **Decided (owner, 2026-12-21):**
1. **Select for verdict flips.** The next item is the safety-lemma row
   closest to WIRED or ENFORCED, measured by what it lacks, from the triage
   below. File order no longer decides.
2. **Triage review findings.** Fix a finding now only if it breaks the lemma
   being built, or is a security hole of High severity or worse. Every other
   finding goes on the owed list with an architect default.
3. **Report the counter every tick,** and say plainly when it did not move.
4. **Per-row triage first:** for each of the 19 UNBUILT and 17 WIRED rows,
   what it still lacks, ranked by cost. Recorded below when done.

#### Triage, part 1: the 17 WIRED rows (2026-12-21)

Read-only delegate pass, with the gate claim re-checked here. The gate's
ENFORCED needs, all at once (`lemma-obligations.py:243-251`):
- caller evidence;
- an Anneal unit whose README row claims the ID;
- a kernel ⇒ lemma bridge in `REPLAY_DECLS`, in a module with a
  `kernel-bridge-sync` marker for one of the row's units;
- a runnable `@lemma:` scenario;
- a killed mutant whose patch applies.

**Gate defect, confirmed here.** On a copy of the tree with I-L4, I-C2b
and I-L3 set to ENFORCED, only I-L3 failed. I-L4 and I-C2b passed,
although both rows' notes say the shipped decision is not the kernel's:
- I-C2b's fence is `reclaim_allowed`, not `can_gc_chunk_with_hold`;
- I-L4's `gc_boundary` is a plain `min`, and the prune path checks no pin.

The gate never checks that the enforcement point calls the unit's kernel.
**Owed, first item:** the gate requires an enforcement point or caller
citation to name a function of the claimed unit's kernel, and resolves it
against `kernel-coverage.py`'s live-caller data. I-A1's row must then
cite `next_audit_sequence`.

**Honestly reachable ENFORCED, cheapest first:**
1. **I-C2b** (S–M): a fence kernel in a crate `kiseki-chunk` can reach,
   plus a bridge from "held > 0 ⇒ no drop".
2. **I-L3** (S–M): the I-A1 pattern. A next-seq kernel in `shard_kernel`,
   the log unit claims the ID, and a bridge in `BridgeLogShardKernel`.
   Pruning is a named hypothesis.
3. **I-N3** (M): a kernel for `plan`'s remove gate, with a bridge over
   `drain_I_N3_quorum`.
4. **I-L2** (M): a thin kernel for the snapshot set-membership test.
5. **I-L4** (L): pin check on the prune path, view consumers (#337), two
   unbridged conjuncts.

**Not honestly reachable under today's definition (11):**
- I-L1, I-L15 and I-K21 are properties openraft holds, or the command's
  shape holds;
- I-K1, I-K2, I-K4 and I-Auth1 are confinement or crypto data flow
  (aws-lc, rustls);
- I-A6, I-N6, I-T4c, I-D2 and I-NG23 are `Recorded` emission.

A unit claim plus a bridge whose hypothesis is the lemma would satisfy the
gate for these, and would be vacuous. **Owner decision owed (D42):** keep
ENFORCED as is? Then today's WIRED rows top out at 14 of 45 ENFORCED
(9 now plus the five above), before any UNBUILT row is counted. Or add a verdict for lemmas whose decision is data
flow or a third party's, enforced by a killing test and a tagged scenario
but with no proof bound?

Side items that change no verdict: tagged scenarios for I-K21, I-T4c, I-D2
and I-NG23 (S each).

#### Triage, part 2: the 19 UNBUILT rows, and the combined order (2026-12-21)

Read-only delegate pass. Claims re-checked here: the gate's WIRED bar
(`lemma-obligations.py:238-244`), D27a's status, and #364 (OPEN).

**Second gate defect.** WIRED needs only a non-empty enforcement point and
caller text. No test or mutant is required: the mutant column is checked
only when it is filled. All 17 current WIRED rows do carry killed mutants,
but that is convention. **Owed with the first gate fix:** WIRED requires a
killed mutant whose patch applies.

**UNBUILT → WIRED, by cost:**
- **I-T3 (S, candidate).** The delegate reports that the code
  (`tenant_grpc.rs::require_fabric`) and a falsifying test
  (`keyserver_binary.rs:533`) exist, and that the row's blocker is stale
  (D26c decided, G41b resolved 2026-12-19). #364 is still OPEN. To
  re-check before building: whether #364's "one gateway holds every
  tenant's KEK" is what `I_T3` states.
- **I-WA8 (M).** Advisory lifecycle records need the caller's identity
  first (I-WA3).
- **I-A7 (L, in progress).** Holds and splits are done. Still to record:
  - `CreateNamespace` (three entry points);
  - the key lifecycle (keyserver rotate and shred; needs a keyserver audit
    sink, D29c);
  - maintenance mode, `register_peer`, and access request, approve and deny;
  - `ReplicationBlocked`, which has no event type. It is vacuous today,
    and whether it blocks WIRED needs a ruling.
- **Blocked on D27a:** I-V1, I-V3 and I-CS2 (M each), plus I-V2 and I-V5
  (L). With D27b, also I-K9.
- **L or larger, other blockers:**
  - I-NG7 (D30c re-pass), with I-A3 behind it;
  - I-T1 (no per-tenant cache ships);
  - I-L7 (D26e build);
  - I-L17, I-L16 and I-L14 (#338);
  - I-CC12 (#341);
  - I-WA5 (D29d, deferred by the owner);
  - I-V4 (D27d, #333).

**Stale notes to fix with their rows:**
- I-T3 says an architect decision is owed;
- I-WA8 calls G40a open;
- the I-A7 review's item 18 says no `@lemma:I-A7` scenario exists;
- the I-L7 escalation still says "decision owed".

**D27a's status is inconsistent in this file.**
- At :6116 it is listed as an architect decision, with (a) recommended.
- The 2026-12-18 architect pass chose (a), with refinements: the store is
  per-shard `π(σ_s|≤last_applied)` plus the overlay, and "caught up" is
  measured against a leader-confirmed index.
- The 2026-12-19 I-V1 verdict records it as owed by the owner.

It is put to the owner rather than resolved here, because it unblocks five
rows.

**Combined order (rule 1 of the selection rule):**
1. Gate fixes. ENFORCED must cite a live caller of the claimed unit's
   kernel; WIRED must have a killed mutant. No verdict flips, but the
   counter cannot be trusted without them.
2. I-T3 → WIRED (after the #364 re-check).
3. I-C2b → ENFORCED.
4. I-L3 → ENFORCED.
5. I-WA8 → WIRED.
6. I-N3 and I-L2 → ENFORCED.
7. I-A7 → WIRED.
8. If D27a is decided: I-V1, I-V3 and I-CS2.

#### Gate fixes built (2026-12-21, item 1 of the combined order)

`verification/lemma-obligations.py`:
- **ENFORCED** now requires an enforcement point naming a function of a
  claimed unit's kernel (from the unit's `request.json` source files) that
  `kernel-coverage.py`'s `classify` reports as `live`.
- **WIRED** now requires a killed mutant.

Rows fixed:
- I-A1 and I-A2 lacked the citation: I-A1 named only the state machine, and
  I-A2 the wrapper `in_query_scope`.
- Both kernels have live callers (`next_audit_sequence` from
  `raft/state_machine.rs::apply_command`; `include_in_tenant_export` via
  `in_query_scope`), so both rows now cite the kernel function. This was a
  citation gap, not an enforcement gap.

Results:
- Real tree: OK, figures unchanged (9 / 17 / 19).
- Negative tests on a copy of the tree, all three FAIL as they should:
  - I-L4 set to ENFORCED fails (no live-called function of its kernels);
  - I-C2b set to ENFORCED fails the same way;
  - I-L3's mutant cell emptied fails ("WIRED lacks a killed mutant").
- Before the fix, the first two passed.

The map's verdict definitions are updated to match.

#### Gate fix, adversary review and response (2026-12-21)

The review of #501 found the first version did not do what it claimed:
- **F1 (High):** citing *any* live function of the same kernel passed.
  I-L4 passed with I-X3's `watermark_admits`; I-C2b with I-K15's
  `cache_ttl_valid_secs`.
- **F2 (High):** any word in the file passed (`shard_kernel.rs::new`, from
  a doc comment).
- **F3 (High):** "live" is two name-based hops, not reachability.
  Removing I-A1's kernel call left `next_audit_sequence` live through
  same-named `append` functions.
- **F5 (Medium):** another lemma's bridge for the same unit passed.

Fixed. ENFORCED now requires all of:
- the cited kernel function is a `pub fn` of the unit's source;
- its Spec.lean contract predicate (`body.identity = rust-path-v1::<fn>`,
  minus the generic `SatisfiesPost`) is reached by the row's own bridge,
  whose name carries the lemma ID;
- the row also cites a function that kernel-coverage reports as a direct
  caller.

I-L5 and I-K6 now cite their real call sites (`lib.rs::write_durable`,
`master_keys.rs::retain`).

**Attacks re-run on a copy of the tree, all FAIL now:**
- I-L4 and I-C2b flipped bare;
- each with another lemma's live predicate;
- I-L4 with a doc-comment word;
- I-C2b with I-K15's bridge;
- I-A1 with no call site;
- I-L3 with no mutant.

Before the fix, the other-predicate and doc-word attacks passed. Real tree:
OK, 9 / 17 / 19.

**Limits recorded in the map and the docstring:** the call binding is a
name match, not root reachability; "killed" is self-reported. Not fixed:
the reviewer's note that two WIRED mutant patches (I-L15, I-N3) touch no
file of their own enforcement point. That is a candidate rule for later,
not a defect in this item.
#### I-T3 → WIRED (2026-12-21, item 2 of the combined order)

Re-check before building, as owed:
- #364's concern, one gateway holding every tenant's KEK, was decided by
  D26c and closed in the spec as G41b (2026-12-19). `I-O3` now puts the
  node gateway inside each served tenant's trust domain, on condition its
  key cache is locked and excluded from core dumps.
- `I_T3` (`TheoremNLemmas.lean:58`) says a principal holding a key in
  tenant t's domain holds t's KEK. In the prose: no access by other tenants
  or by shared processes outside the trust domain.

Enforcement points:
- `require_fabric` (keyserver ensure and fetch admit only `fabric`
  certificates);
- `key_memory_lock_verdict` (production refuses unlocked key memory, in
  both binaries).

Mutants, both killed:
- `I-T3` (`require_fabric` admits any certificate), killed by
  `keyserver_delivers_tenant_keys_to_storage_nodes_only`;
- `I-T3-lock-condition`, killed by
  `only_production_refuses_unlocked_key_memory`.

Scope is recorded in the row: custody only; cross-tenant use inside the
gateway is I-T1 and I-K*. No `@lemma:I-T3` scenario. Not ENFORCED: no
unit decides custody.

**Withdrawn after the adversary review (2026-12-21): I-T3 stays UNBUILT.**

The delivery gate is sound:
- `require_fabric` fails closed;
- no other RPC returns key bytes;
- the keyserver's Raft group is keyserver-only and sealed.

`I-O3`'s condition, that the gateway's key cache is locked and dump-excluded,
is not enforced:
- the boot check locks one 32-byte probe;
- `mlocked()` has no caller;
- per-request `LockedSecret32` drops `munlock` whole pages, which is not
  reference-counted, so they unlock cached keys;
- `tenant_keys.rs:63` and `TenantRoot::from_bytes` make unlocked copies;
- a `disable_core_dumps` failure only warns under production;
- the keyserver locks no tenant key (citing `keyserver.rs:324` as I-T3
  evidence was wrong).

The row records the built half, and its mutants stay as evidence. Next
build item, the one that flips I-T3 (security, High):
1. under production, refuse to cache keys that are not locked;
2. borrow cached keys instead of building per-request copies, or
   `mlockall` under production;
3. make a core-dump disable failure fatal under production;
4. a binary test with `RLIMIT_MEMLOCK=0` that kills the call-site mutants.

Analyst note owed: `GroupCustody` (one key group per principal) does not fit
a multi-tenant gateway process unless a principal is read as a trust
domain.

**Counter: 9 / 17 / 19, unchanged.**

#### I-T3: the key-lock condition built (2026-12-21)

This is the build the #502 review named.
1. **Page locks are reference-counted** in `kiseki-crypto::mem_protect`.
   `munlock` happens only when a page's last secret is released. Before
   this, any per-request `LockedSecret32` drop unlocked the cached keys on
   its page. The new test reads `VmLck` and failed on the old code.
2. **Under production the cache serves only locked keys.** This applies to
   fetched keys, to `kek_until`'s KEK, and to the gateway's per-request KEK
   and root copies. The decision is `key_material_admitted`, with the flag
   set from the profile in `runtime.rs`. `TenantRoot` is now a
   `LockedSecret32`.
3. **Under production a core-dump disable failure stops the node**
   (`core_dump_verdict`).
4. **No unlocked intermediate map.** `TenantKeyMaterial::from_parts` copies
   from the keyserver response straight into locked memory.

Tests:
- `tenant_keys_locked.rs` runs in its own process with `RLIMIT_MEMLOCK` 0.
- A binary test runs `kiseki-server` under production with `ulimit -l 0`
  and matches the lock verdict's own message; nothing had covered that call
  site.

Mutants: 7 killed, listed in the row. Not killed by a test:
- the per-request copy check, because a copy on an already-locked page
  reads as locked;
- the core-dump call in `main`.

Defaults recorded as limits in the row, for the analyst:
- derived per-request keys are transient, zeroized and dump-excluded, not
  locked;
- in-transit gRPC buffers are not locked;
- a fabric certificate is assumed issued only to a production node;
- a principal is read as a trust domain.

**I-T3: UNBUILT → WIRED. Counter: 9 ENFORCED, 18 WIRED, 18 UNBUILT.**

Adversary review: WIRED holds once the row is amended.
- Fixed now:
  - H1, an unlocked KEK copy handed to the AEAD on every chunk
    operation, now `TenantKek::locked_key`;
  - M1, `MADV_DONTDUMP` on an unaligned address never took, so pages
    are now marked and a failed mark counts as not locked; red test and
    mutant;
  - L1, a stale doc comment.
- Recorded as limits in the row, under the selection rule:
  - M2, `RLIMIT_CORE` relies on the dump handler;
  - M3, the runtime production flag has no killing test;
  - M4, a small `RLIMIT_MEMLOCK` passes boot and then fails closed
    while serving, plus a per-request lock cost;
  - L2, unzeroized by-value stack copies.
- L3 (the `VmLck` test needs nextest's process-per-test) is noted
  here.
- Owed: `PR_SET_DUMPABLE`, and a boot probe sized to the expected key
  cache.

#### I-C2b → ENFORCED: the reclaim fence is a proven kernel (2026-12-21, item 3 of the combined order)

Lemma I-C2b. New unit `inplace_reclaim_fence_kernel`. New bridge
`BridgeReclaimFenceKernel.bridge_I_C2b`. Role: implementer.

**Architect default: a new unit.** `kiseki-chunk` cannot depend on
`kiseki-control` (`module-graph.md`), so it cannot call the proven
`can_gc_chunk_with_hold`. The new unit proves `reclaim_permitted(holds,
behind) = holds = 0 ∧ ¬behind` in `crates/kiseki-chunk/src/reclaim_fence_kernel.rs`.
- Its MIR has the same shape as `can_gc_chunk_with_hold`, so its proof is
  that one's, re-indexed.
- `ReclaimFence::reclaim_allowed` calls it. Every reclaim path on a node
  reaches that fence.

The bridge proves `I_C2b` from the kernel's contract under `ReclaimByFence`.
That hypothesis states that the hold count the fence reads is positive while
the chunk is held in the replicated state. The control state machine's apply
and snapshot-install calls establish it in code; it is not proved.

**Required CI job name left as it is.** The job is still called "24 MIR
Units + 5 Protocol Models". Ruleset `main-2` requires it by that name, so
renaming it is an owner change.

Checks:
- Mutants killed: `I-C2b-fence-kernel-ignores-holds` and
  `I-C2b-fence-caller-drops-holds`, plus the existing `I-C2b`.
- `make` rc=0.
- `make verify-lean` rc=0: 25/25 units, 154 declarations audited, nanoda
  replay passed, kernel coverage 137/156.
- Gate attacks on a copy of the tree, both failed as they should:
  - drop the caller citation;
  - cite the tenant-policy bridge.

**Counter, with #503 (I-T3) merged: 10 ENFORCED, 17 WIRED, 18 UNBUILT.**
Next: I-L3 → ENFORCED.

#### D27a and D42 settled as architect defaults (2026-12-21)

The owner was asked about both, then said they should not be waiting
on owner input. The standing mandate is that a choice no ADR settles
becomes a recorded architect default and work continues. This entry
supersedes the "owed by the owner" wording at the I-V1 verdict
(2026-12-19), at "D27a's status is inconsistent" and at the D42
paragraph above. The owner may still reverse either.

- **D27a = (a)**, as the 2026-12-18 architect pass chose it:
  - the composition store is the per-shard `π(σ_s|≤last_applied)` plus
    the overlay;
  - a read waits until applied reaches a leader-confirmed index.
  - I-V1, I-V3, I-CS2, I-V2 and I-V5 are now unblocked and join the
    combined order after I-A7.
- **D42 = no new verdict.** The eleven WIRED rows whose decision is
  openraft's, rustls's or aws-lc's, or `Recorded` emission, stay WIRED.
  - Each such row's notes say why ENFORCED is not reachable.
  - That changes no code, and a verdict can still be added later.
  - The honest ENFORCED ceiling from today's WIRED rows is therefore 14
    of 45, before UNBUILT rows are built.

#### I-L3 → ENFORCED: the apply's sequence step is proven (2026-12-21, item 4 of the combined order)

Lemma I-L3. Unit `inplace_log_shard_kernel`, now 9/9 bodies, with the new
`next_delta_sequence`. Bridge `BridgeLogShardKernel.bridge_I_L3`. This
follows the I-A1 pattern, as the triage planned.
- `append_delta_inner` sets the tip by `next_delta_sequence(tip)` (`tip + 1`,
  saturating at `u64::MAX`) and appends one delta there. Before this it was
  an open-coded `+= 1`.
- The bridge proves `I_L3` through a sequence-keyed `DeltaStore`. Each step
  either leaves a shard's logical log alone or applies one delta at the
  kernel's next sequence, below the maximum.

Named hypotheses, recorded in the row:
- nothing else writes the delta vector;
- the tip stays below `u64::MAX`;
- the model's log is the logical log `1..tip`, so GC's physical prefix drop
  is outside the map (`I_L4` governs it).

Test: `each_apply_appends_above_the_tip_and_keeps_the_committed_prefix`.
Like the I-A1 pattern, it binds existing behaviour, so it was not red
first. The two mutants show that it bites.

Checks:
- Mutants killed: `I-L3-next-seq-repeats-tip` and `I-L3-apply-skips-kernel`.
- `make` rc=0.
- `make verify-lean` rc=0: 25/25 units, 155 declarations audited, replay
  passed, kernel coverage 138/157.

**Counter: 11 ENFORCED, 16 WIRED, 18 UNBUILT.** This branch is stacked on
#504.

**Owed (CI):** two required jobs hit GitHub's 15-minute limit today with
no test failing: Clippy on #502 and BDD @smoke on #504. Each was rerun. If
it recurs, raise the job's `timeout-minutes` or split the job.

Next: I-WA8 → WIRED.
#### I-C2b adversary review: the hold-ack window closed (2026-12-21)

The review covered I-C2b and I-L3. Its I-C2b verdict was "ENFORCED with
amendments". One finding was a real retention-hold violation, so it was
fixed rather than only stated.

**H1: the hold-ack window.** The leader acks `SetRetentionHold` once every
voter has *appended* the entry. A follower's fence learns it is caught up
from asynchronous metrics, so it could reclaim a chunk after the hold was
acked.
- Fix: the multiplexed transport gained a per-group append hook,
  `register_shard_with_append_hook`.
- The control group's hook notes the index in the fence before the entries
  reach openraft, so before the follower can ack them.
- The fence stays closed while applied < appended.
- A reader/writer gate makes each reclaim's check-and-free atomic against
  `note_appended`, `set_held` and losing catch-up.
- Test: `every_follower_notes_an_acked_entry_before_acking_it`, 3 nodes
  over TCP.
- A GC sweep checked the fence once. Now every chunk's free is fenced
  (`ChunkOps::gc_fenced`), in both the memory and persistent stores.

**M1:** the test-knob `delete_chunk_force` bypassed the fence. It is now
fenced.

**M2, M3, H2 and L1–L3** belong to I-L3, apart from the citation and
wording fixes in the I-C2b row (L1, L2).

Mutants:
- Killed: `I-C2b-follower-acks-unnoted`, `I-C2b-fence-ignores-unapplied`,
  `I-C2b-sweep-skips-fence`, `I-C2b-persistent-sweep-skips-fence`,
  `I-C2b-force-delete-unfenced`, and `I-C2b` (regenerated).
- Deleted as equivalent: two "sweep goes on after a refusal" mutants. A
  refused call frees nothing, so the `break` is only an early exit.
- Not killed: the gate itself, a concurrency interleaving.

Progress cost, stated in the row: after a leader change truncates an
appended suffix that was never committed, the fence stays closed until the
log grows past that suffix again.

Checks:
- `make` rc=0.
- BDD `@lemma:I-C2b` 3-node scenario: 1/1 passed.

I-C2b stays ENFORCED.

#### I-L3 adversary review: the single-node path brought under the kernel (2026-12-21)

The review's I-L3 verdict was "ENFORCED with amendments". H2 was a real
violation on a production path, so it was fixed.

**H2.** A node with no Raft peers runs `PersistentShardStore` over
`MemShardStore` in production. That store's apply open-coded `tip + 1`.
Worse, its split **drained** the upper half out of the source, which
removed committed deltas from the source shard's log. The admin
`SplitShard` RPC reaches it.
- The apply now calls `next_delta_sequence`.
- The split now copies the upper half, as the Raft path's
  `redistribute_upper_half` already did.
- `shard_split_redistributes_deltas` had asserted the drain (source plus
  new equals the original count). It now asserts the copy: source 6, new 3.
- Test `a_split_keeps_the_source_shards_committed_log`, red first.
- Mutants `I-L3-single-node-append-at-tip` and `I-L3-split-drains-source`
  are killed.
- The merge moves no deltas, so copying creates no duplicate on merge.

**M2, stated as hypotheses rather than fixed.**
- Snapshot install replaces tip and deltas. Raft's log matching (`I-L2`)
  makes the installed log extend the committed one.
- `OpenRaftLogStore::compact_shard` keeps one delta per key, which would
  break `I_L3`. It has no production caller: both `LogOps` forwards in
  `kiseki-server` are `#[cfg(test)]`.
- The row's earlier "nothing else writes the vector" was wrong, and is
  withdrawn.

**M3:** the row now says the mutants die through the sequence-keyed
store, not through the test's prefix half.

**L1:** stale citations replaced.

**L3:** `REPLAY_DECLS` holds 62 bridge and 12 theorem declarations, not
63 and 11. The protocol bridges number 42, not 43. Corrected in
CLAUDE.md, INDEX.md and README.md. `formal-verification.md`'s opening
line still said 24 units and 162 functions; it now says 25 and 165.

Checks:
- `make` rc=0.
- BDD scenarios matching "split": 14/14 pass.
- No kernel or Lean changed, so `verify-lean` was not re-run.
- Gate: **11 ENFORCED, 16 WIRED, 18 UNBUILT**, unchanged by the fixes.
#### I-C2b fix re-review: a deadlock and a restart window closed (2026-12-21)

A fresh adversary review of the hold-ack fix found that it did not hold
as committed.

**C1 (Critical), introduced by the fix.** Two paths took the same two
locks in opposite orders:
- `gc` took the store lock, then the fence's gate.
- `fenced` took the gate, then the store lock.

parking_lot's task-fair RwLock let a parked fence writer close the cycle,
wedging chunk I/O and the control Raft's append path. The reviewer
reproduced this on parking_lot alone.
- There is now one lock order: store, then gate.
- Test `a_fence_writer_is_not_blocked_by_a_delete_waiting_for_the_store`
  was red first.
- Mutant `I-C2b-fenced-gate-before-store` is killed.

**H1: the restart window.** `appended` lived only in memory. A follower
whose persisted commit index trailed an acked hold reopened its fence
after a restart, until the next heartbeat.
- Startup now notes the whole local control log as appended, before Raft
  can apply.
- Test `a_restarted_node_counts_its_whole_log_as_appended`.
- Mutant `I-C2b-restart-forgets-appended` is killed.

**M1, pre-existing code.** The wait returned `Ok` when the node lost
leadership mid-wait. It now fails, through `voters_wait_step`.
- Test `a_wait_that_loses_leadership_fails`.
- Mutant `I-C2b-lost-leader-acks` is killed.

**M2 and L1 are stated in the row, not fixed.**
- M2: a rejected append can hold the fence closed, a progress cost.
- L1: the leader's own fence depends on metrics ordering.

**L2:** two stale patches were regenerated. Every I-C2b patch applies.

Checks:
- `make` rc=0.
- BDD `@lemma:I-C2b` scenario: 1/1 passed.

I-C2b stays ENFORCED.

**I-L3 re-review (2026-12-21): the code holds; one claim corrected.**
- The H2 entry above said the admin `SplitShard` RPC reaches the drain on
  the production single-node store. It does not:
  - `PersistentShardStore` does not override `split_shard`, and the trait
    default refuses.
  - The drain was reachable only on the in-memory node with no
    `data_dir`.
  - The apply fix is on the production path.
- The row now says so. It also states two further limits:
  - the `u64::MAX − 1` sentinel collision;
  - split followed by merge serves stale copies (merge is UNBUILT,
    `I-L14`).
#### I-WA8 → WIRED: advisory lifecycle recorded by route (a) (2026-12-21, item 5 of the combined order)

Lemma `I_WA8` = `Recorded E .advisory`: one record per occurrence, with
the caller's tenant, in 𝒜 at the next step. No Lean unit or bridge reaches
it, so WIRED is the ceiling.

**What was built.**
- `AdvisoryGrpc::record` calls `append_committed` before the occurrence
  takes effect, and refuses the call (`Unavailable`) if the record is not
  durable.
- Covered occurrences: `declare-workflow`, `budget-exceeded`,
  `phase-advance`, `phase-advance-rejected` and `end-workflow`.
- Phase advance is decided on a clone, recorded, then applied.

**Architect defaults, recorded now.**
- (a) **The caller's tenant is the workload certificate's tenant SAN**
  (`tenant_identity`). It is not `control_role_for`, which since D26a-ii
  accepts only a tenant *admin*'s certificate. Advisory callers are
  workloads.
- (b) **With TLS, a certificate naming no tenant is refused**
  (`PermissionDenied`). Without TLS (development) records carry no
  tenant.
- (c) **The advisory runtime starts before `run_main` builds the audit
  log.** It therefore holds a once-set `AuditSlot` and refuses lifecycle
  calls until the slot is set, rather than run them unaudited.
- (d) **Not covered.** `telemetry-subscribed` has no occurrence: the RPC
  is unimplemented. Four policy rejections have no code path producing
  them: `profile_not_allowed`, `priority_not_allowed`,
  `retention_policy_conflict` and `scope_violation`. `scope_violation`
  needs I-WA3's ownership check. Each must call `record` when built.

**Tests.**
- Three unit or integration tests.
- One `@lemma:I-WA8` scenario against the real binary
  (`workflow-advisory.feature`). It needs `KISEKI_ADMIN_AUTH_DISABLED` to
  read the audit log back.

**Mutants killed.**
- `I-WA8`: no record.
- `I-WA8-unaudited-when-no-log`.
- `I-WA8-wrong-tenant`: the tenant-admin check instead of the workload
  check.
- `I-WA8-slot-never-set`, killed by the scenario: the declare is refused
  with `Unavailable`.

**Checks.**
- `make` rc=0.
- The scenario passes.
- The stale "G40a open" note was fixed with the row.
- Gate on this branch, before merging `main`: 9 ENFORCED, 19 WIRED,
  17 UNBUILT (I-WA8 UNBUILT → WIRED).
- After merging `main` (#504, #505): **11 ENFORCED, 17 WIRED, 17
  UNBUILT** of 45.

Next: I-N3 and I-L2 → ENFORCED (item 6). An adversary review of this
I-WA8 build runs before merge.

**I-WA8 adversary review (2026-12-21): holds with amendments, fixed before merge.**
- **High-1:** advisory records could flood the node's shared D32b audit
  budget and delay data-path lease grants. Fixed: lifecycle calls are
  admitted at **50/s, burst 100 per node** before being decided or
  recorded; excess calls get `RESOURCE_EXHAUSTED` with no record and no
  effect.
  - *Architect default (recorded now):* a refusal at admission is a
    transport-level throttle, not a lifecycle occurrence, so it writes no
    record.
- **Low-1:** probe, record and apply could interleave across calls. Fixed:
  lifecycle calls are serialized by the same admission lock.
- **Medium-1:** a declare dropped mid-record leaked its budget slot. Fixed
  with a drop guard.
- **Medium-2:** a production single node could record without a tenant.
  Fixed: under the production profile a tenantless lifecycle call is
  refused.
- **Medium-4:** the TCP stream acked `phase_advance` messages. Fixed: it
  now refuses lifecycle message types.
- **Low-3:** test gaps closed.
- **Medium-3** is escalated to
  `specs/escalations/2026-12-21-advisory-audit-queue-vs-route-a.md`:
  ADR-021 §1's drop-on-overflow queue against route (a), and a possible
  cross-runtime coupling through the cached audit forward channel.
- The other Lows are stated in the row.
- Mutants: 6 new killed, `I-WA8.patch` regenerated, and every I-WA8 patch
  applies.

**I-N3 → ENFORCED (2026-12-21, item 6).**
- The drain driver's removal floor (`healthy.len() >= rf`) is now the
  kernel `voter_removal_keeps_floor`, proven as body_7 of
  `inplace_node_drain_kernel`.
- `BridgeNodeDrainKernel.bridge_I_N3` proves `I_N3` from that kernel under
  `DrainByFloor`, by induction over the trace (`floor_holds`).
- Mutants `I-N3-floor-kernel-off-by-one` and `I-N3-plan-ignores-floor`
  were killed. `make` passes, and the Lean build passes with 158
  declarations and the nanoda replay.
- Lemma gate after merging `main` (which has #506):
  **12 ENFORCED / 16 WIRED / 17 UNBUILT**, re-run by `lemma-obligations`.
- The adversary review says it holds with amendments; the amendments are
  in the row:
  - the verdict covers the quorum conjunct only;
  - RF is the constant 3, and the cluster needs at least 3 nodes;
  - copies are counted as voters;
  - **owed:** the floor counts a down but non-draining voter as healthy,
    so the driver can leave fewer than RF live voters. *Architect
    default:* the membership floor stands, and a liveness term is owed.
**I-L2 deferred; I-A7 `CreateNamespace` recorded (2026-12-21).**
- **I-L2** is deferred, as an *architect decision*:
  - The supervisor's prune passes exactly the state machine's
    `recent_incorporated` snapshot to `remove_seqs`. A kernel at that point
    would decide only "this seq is in the incorporated set": an identity
    predicate, which is a wrapper, not enforcement.
  - A useful kernel needs `recent_incorporated` to carry each entry's log
    index, so that it can check the index against the local applied
    index. That refactor is owed.
  - The verdict stays WIRED, from the scenario and its mutant.
- **I-A7: `CreateNamespace` is recorded by route (a)** (R1 rev 4).
  - One helper, `control_audit::topology_change_audited`, is used by both
    production proposers: the admin topology route and the gateway's
    first-touch provisioner.
  - The record goes to the owning tenant's trail. A first cut made it
    system-scoped, like a split, and the adversary review showed that
    breaks `A_export`; it was fixed before merge.
  - *Architect default:* a non-leader refuses before recording, since
    nothing is attempted.
  - **Owed from the review:**
    - the state machine must say whether it created the namespace, so a
      race loser's record stops claiming `applied`;
    - split records are tenantless, the same `A_export` gap;
    - the architect must decide whether `ControlService::create_namespace`
      and `/admin` `api_create_namespace` are topology changes;
    - the first-touch fallback is unrecorded; this is stated in the row.
  - Four mutants killed. The `@lemma:I-A7` scenario passes.
  - The verdict stays UNBUILT, because key lifecycle, other policy and
    `ReplicationBlocked` are still unrecorded.
  - **The counter did not move:** 12/16/17 after merging `main`
    (#507 merged), re-run by `lemma-obligations`.
- Process trap found: `make -n test-slow`'s BDD line does not rebuild
  `kiseki-server`. A scenario run after a server edit needs `cargo build
  -p kiseki-server` first. The first run here failed against a stale
  binary.

**I-V1 → WIRED (2026-12-21).**
- A derived view is now a log consumer. The stream processor reports each
  view's watermark as `view:<id>` on its source shards.
- On the in-memory and persistent stores, that report joins the GC
  minimum directly.
- On the Raft store, the watermark gather takes each voter's floor as the
  slowest of its hydrator and its views (`node_floor`). The verified
  `watermark_admits` then keeps the boundary at or below every floor.
- Two red-first tests and three killed mutants.
- Not ENFORCED: there is no bridge, because the floor is a fold over
  consumer names.
- Adversary review: holds with amendments.
  - **High F1 fixed before merge.** A view already below the boundary
    would have reported a stale position forever and stopped GC. It is
    now left out and logged. Red-first test, mutant killed.
- **Owed:**
  - views start at 0, not at the boundary, and rebuilding one from the
    shard base is not built;
  - a restart race: a view reports after the hydrator;
  - no end-to-end test through the state-machine prune;
  - floors freeze for dead or discarded views;
  - views on non-voters are not gathered.
- Lemma gate: **12 ENFORCED / 17 WIRED / 16 UNBUILT.**

**I-V1 reconciliation (2026-12-22).**
- #510 was built without reading the 2026-12-19 I-V1 architect verdict.
  This was a "check, don't infer" miss.
- That verdict is reconciled with D27a = (a), the architect default of
  2026-12-21:
  - **The hydrator is the I-V1 view.** It was already gathered, so the
    WIRED verdict stands on it. Its creation rule is `guard_replica_add`,
    and its gap check is §D6.3.
  - **#510 chose "registered"** for the `NoopHandler` loop, one of the
    verdict's two options.
- **Owed:** retiring that loop, which is the verdict's other option and
  removes F4's GC hold, and refusing view creation once
  `gc_boundary > 1`.
- **Process fix:** before an item starts, grep the parity file for the
  lemma ID and for every D-number its row cites.

#### I-V3, design (2026-12-22, combined order after I-V1)

Lemma I-V3. Unit `inplace_view_pin_kernel` (new function). No bridge yet.
This is the architect pass, read-only, recorded as decided.
- **Framing.** POSIX writes are never fast-acked (`ops.rs:64`, ADR-047
  F-3). I-V3's `ackIntent` case is therefore cross-surface: write
  through S3 or native, read through POSIX. The same-surface case
  (NFS write, read through another node) is I-CS1's `ackSync` conjunct.
  One mechanism closes both.
- **Mechanism: (i), a leader barrier.** A POSIX read on any node first
  gets a barrier from the shard leader. The leader:
  1. snapshots its pending intents (MF-3 puts every acked intent in the
     leader's store);
  2. waits until none of them is still pending;
  3. confirms leadership with openraft `ReadIndex`;
  4. returns its tip.

  The reading node then waits until its hydrator's `last_applied` reaches
  that tip.
- **Rejected:**
  - (ii), serving the overlay, makes `I_s` visible (D5, and the
    2026-12-15 strike of ADR-047 §6);
  - (iii), a client token, is I-V5's mechanism, and NFS cannot carry one.
- No ADR conflict: ADR-013 ("open() on any node"), and ADR-040 §D7's
  retry budget is reused.
- **Decision point:**
  `view_pin_kernel::posix_read_floor_met(applied, required) = applied ≥ required`.
- **Scope of WIRED:** NFS and pNFS reads (the gateway read, LOOKUP,
  GETATTR, READDIR). S3 and native reads stay ungated: object semantics,
  and the I-L2 scenario requires S3 followers to answer 404.
- **Not ENFORCED until:**
  - a bridge with hypotheses H1, barrier soundness, and H2, the served
    state is `viewAt applied` (I-V2, UNBUILT);
  - FUSE coverage. FUSE writes are fast-acked and its reads are
    ungated: `specs/escalations/2026-12-22-fuse-writes-fast-acked-and-reads-ungated.md`.
- `last_written_seq` is deleted. It is never written, it is per node,
  and it compares a `kiseki-view` watermark rather than the store the
  read is served from.
- **Architect default (owner may reverse): accept the per-read barrier
  cost on POSIX.** Every POSIX read pays a leader round trip, a
  `ReadIndex` heartbeat and a backlog drain. Concurrent barriers per
  shard are coalesced, and the cost is owed a measurement.
- **Analyst note owed:** `invariants.md:85` says "the stream processor
  enforces it". Under D27a = (a) the gateway enforces it.
- **Build order:**
  1. kernel and Spec contract;
  2. `LogOps::read_barrier`, leader and aux-RPC follower;
  3. gateway `ReadSurface::Posix` and the floor wait;
  4. NFS and pNFS callers, with `ServiceUnavailable` → NFS4ERR_DELAY;
  5. delete `last_written_seq`;
  6. two `@lemma:I-V3` scenarios (follower hydrator paused; leader
     incorporation paused), mutants on the kernel and on the drain.

**I-V3 → WIRED (2026-12-22), built per the design above.**
- Kernel: `view_pin_kernel::posix_read_floor_met`, the unit's 7th body.
  Spec contract `PosixReadFloorContract`; the single-unit Anneal run
  passed.
- Log: `LogOps::read_barrier`. The default is 0 for stores without a
  Raft group.
  - `RaftShardStore::posix_read_barrier` serves it on the leader with
    `leader_read_barrier`.
  - Followers forward it over the new `read_barrier` aux tag.
  - The barrier refuses until the supervisor's election recovery has
    finished (a new per-shard `read_recovered` flag).
  - `SealedLog` and `InstrumentedLogOps` forward it. A wrapper relying on
    the default would silently drop the floor.
- Gateway: `ReadRequest.surface` (`ReadSurface::{Object, Posix}`),
  `await_posix_read_floor`, and `GatewayOps::posix_read_floor`.
  - NFS READ and pNFS DS READ are `Posix`. NFSv4 GETATTR, OPEN-by-name,
    LOOKUP and READDIR call the floor.
  - Not reaching the floor maps to `NFS4ERR_DELAY`, never to `NOENT` or
    `IO`.
  - The barrier call is bounded by the read budget.
- `last_written_seq` deleted.
- Tests:
  - gateway `posix_read_waits_for_the_leaders_barrier`;
  - two `@lemma:I-V3` scenarios.
- Four mutants killed: `I-V3`, `I-V3-read-ungated` (unit), and
  `I-V3-floor-off-bdd`, `I-V3-barrier-skips-drain` (one scenario each).
- The unit test was written after the code. Its red evidence is the two
  mutants, not a pre-change run.
- The NFS client's `read_by_name` error now names the LOOKUP status.
- **BDD harness trap:** `KISEKI_SCENARIO_FILTER=… eval "$CMD"` under zsh
  does not export the filter. The whole suite then runs, and a failing
  pause scenario leaves the shared cluster paused, breaking later
  scenarios. Export the variable, or use `KISEKI_TAG_FILTER`.
- Lemma gate: **12 ENFORCED / 18 WIRED / 15 UNBUILT.**

**I-V3 adversary review (2026-12-22): does not hold. Fixing before merge.**
- **C1, Critical.** The design premise "MF-3 puts every acked intent in
  the leader's store" is false. Three cases ack an intent the leader
  lacks:
  - the leader hop fails and the rescue fills the quorum from followers
    (`intent_fan_coalescer.rs:409-531`);
  - the leader is unknown;
  - a stale leader id sends the fan to a deposed node after the new
    leader's recovery gather.

  The barrier's snapshot then misses the intent.
- **Architect default (owner may reverse), chosen over the two
  alternatives:**
  - The barrier asks the supervisor for an **on-demand recovery round**
    and waits for one that *started after the request*.
  - That round is the election-recovery gather. It takes the union of
    pending intents on at least RF − min_acks + 1 replicas, which
    intersects every ack quorum. The intents restored into the leader's
    store are then drained as before.
  - One round serves every request made before it started, which is
    the coalescing the design promised.
  - This also gives the R4 orphan a pull path whenever a POSIX read
    touches the shard.
- **Rejected:**
  - requiring the leader's ack for quorum, which still loses to a stale
    leader that does not yet know it was deposed;
  - a per-read gather inside the barrier, which duplicates the
    committer's recovery outside its thread.
- **Fixes in the same PR:**
  - H2: NFSv3 maps an unmet floor to JUKEBOX and gates LOOKUP, GETATTR
    and READDIR.
  - H3: NFSv4 gates once at COMPOUND start, before any op (a mutation
    must not run and then answer DELAY).
  - M1: shards without a durable intent store, which have no supervisor
    and accept no fast-acked writes, skip recovery and drain.
  - M2: the gateway's barrier retry backs off.
  - L2: retire drops the shard's barrier state.
- **H1 (leadership flap unseen by the supervisor):** no longer a hole for
  I-V3, because every barrier waits for a fresh recovery round. It stays
  a pre-existing I-L2 concern for the committer itself (owed).
- **Stated as owed:**
  - M3: the node-local `dir_index` fast path can serve a name another
    surface overwrote. This is part of the H2 hypothesis, I-V2.
  - M4: one stalled delta holds POSIX reads on the whole shard.
  - L1: lower-HLC starvation, capped at 5 s.
- Also corrected: the ADR-047 committer-redesign escalation's sentence
  "a stale-leader fan is caught by the new leader's election recovery"
  is false when the fan lands after the gather.

**I-V3 fix re-check (2026-12-22).**
- Verdicts: H1, H2, M1, M2 and L2 fixed; C1 and H3 partially fixed.
- **Fixed in this PR:**
  - The ancient-intent filter could drop an acked-but-unincorporated
    orphan, and the round still served barriers. A round that drops one
    now serves none: the read answers DELAY.
  - The COMPOUND gate's DELAY result for SETATTR lacked SETATTR4res's
    `attrsset` bitmap, a truncated XDR reply. Fixed, with a test and two
    mutants.
- **Stated as owed:**
  - the stale recovery `cluster_size` while a drain promotes a learner
    (pre-existing);
  - serial recovery gathers with no aux-RPC timeout found;
  - NFSv3 name-resolving mutations ungated;
  - the barrier-registration window before the supervisor inserts its
    entry (it fails open, for microseconds);
  - `ReadSurface::default()` fails open.
- `make verify-lean` passed after the main build: 158 declarations
  audited, 0 sorryAx, the formal verification suite passed.

#### I-CS2 → WIRED: D27b settled as an architect default (2026-12-22)

Next item after I-V3 (PR #512), per the combined order's item 8 (I-V1, I-V3,
I-CS2 once D27a was decided). Lemma `I_CS2` (`TheoremLemmas.lean:176`):
an object read answered at `w` covers every log entry that existed at
`t − r.bound`. Unit `inplace_view_pin_kernel` (`is_within_staleness_bound`)
and bridge `BridgeViewPinKernel.bridge_I_CS2` exist; the caller binding does
not (no production view is BoundedStaleness). Spec form, `theorem.md` (R):
`now − time(floor) ≤ max(view preference, compliance floor)`.

D27b ("how BoundedStaleness is configured", owner) was never decided and no
ADR settles it. Per the standing mandate it becomes an architect default,
extending the 2026-12-18 architect pass ("store the bound replicated, not in
the in-process `ControlService`"). The owner may reverse it.
- **Where the preference lives:** a per-namespace `read_staleness_pref_ms`
  in `NamespaceFidelity`, so it rides `CreateNamespace` through
  `cluster_control` consensus and survives replay and snapshot install.
  `#[serde(default)]` keeps older logs and JSON snapshots readable.
  **Withdrawn the same day** (adversary review #2): control Raft entries
  are postcard, so `#[serde(default)]` keeps only JSON snapshots readable,
  and the field would have broken replay of every `CreateNamespace`. The
  preference stays on `Namespace` only, unreplicated and unset in
  production. Under
  D27a = (a) the namespace's composition store is the view, so the
  namespace is the view descriptor.
- **Unset:** `DEFAULT_OBJECT_READ_STALENESS_MS = 5000`, the bound the
  `view-materialization.feature` example uses. ADR-047 promises object reads
  "eventually consistent within the I-CS2 staleness bound", so a non-zero
  default is intended; 0 would make every S3 GET a leader round trip.
- **Effective bound:** the verified `effective_staleness_ms(pref, has_hipaa)`
  (`inplace_tenant_policy_kernel`, I-K9), over the namespace's compliance
  tags.
- **What "fresh as of" means:** per node and shard, `confirmed_at_ms`, this
  node's wall time when it *requested* a leader-confirmed index (openraft
  `ReadIndex`) that its hydrator's `last_applied` later reached. The log at
  that instant is no longer than the index, so the store covers it. Only
  this node's clock is compared with itself. A read is served iff
  `is_within_staleness_bound(confirmed_at_ms, now, bound)`. Otherwise the
  node refreshes, within the read budget, or answers unavailable (S3 503),
  never absent. A completed I-V3 barrier also stamps it.

Built (2026-12-22, branch `parity/i-cs2`, stacked on #512):
- `LogOps::read_index` (default 0) and the `read_index` aux tag: a
  `ReadIndex`-confirmed tip with no recovery round and no drain, served by
  the leader (`RaftShardStore::object_read_index`).
- `InMemoryGateway::await_object_read_floor`: object reads (`read` with
  `ReadSurface::Object`), name lookups and listings meet it. One refresh
  per shard at a time. A completed I-V3 barrier also stamps the
  confirmation. S3 HEAD now answers 503, not 404, when the floor cannot be
  met.
- `ReadSurface::PosixFloorMet` replaces the NFS paths' use of `Object` to
  skip a second POSIX floor; `Object` now means the object floor.
- Evidence:
  - gateway test
    `an_object_read_refreshes_once_its_confirmation_is_older_than_the_bound`
    (red under every mutant: `I-CS2`, `I-CS2-confirmation-not-stamped`,
    `I-CS2-raw-preference`, `I-CS2-object-read-ungated`, `I-K9`);
  - scenario "An object read on a lagging follower is not answered older
    than its staleness bound (I-CS2)", whose mutant
    `I-CS2-floor-off-bdd` is killed.
- Verdicts: I-CS2 UNBUILT → **ENFORCED** (the binding passes:
  `is_within_staleness_bound` cited with its direct caller
  `await_object_read_floor`), I-K9 UNBUILT → **WIRED** (no HIPAA scenario).
  The gate reads 13 ENFORCED / 19 WIRED / 13 UNBUILT on this branch.
- The question of whether `max` lets a compliance floor loosen a stricter
  preference is escalated to the analyst:
  `specs/escalations/2026-12-22-compliance-floor-max-loosens-a-stricter-view.md`.
- `make` rc=0. No kernel or Lean moved, so `make verify-lean` was not run.
  Adversary review in flight before merge.

**I-CS2 adversary review (2026-12-22): the ENFORCED claim does not hold.**
Findings, checked against the code:
- **High #1:** a namespace this node does not know yet gets no floor, so a
  lagging follower answers 404 or an empty listing. In the Lean model that
  is `.ok w none`, which `I_CS2` constrains. Closing it needs a confirmed
  control-plane read the gateway can reach. That is an interface question
  for the architect, and it is owed.
- **High #2:** `#[serde(default)]` on a postcard control-log entry breaks
  replay. The `NamespaceFidelity` field is withdrawn. The four existing
  fields with the same defect are escalated:
  `specs/escalations/2026-12-22-serde-default-on-postcard-control-log-entries.md`.
- **Medium #3:** the kernel was judged at check time, not at answer time.
  Fixed: it is judged at check time plus twice the read budget. New mutant
  `I-CS2-no-answer-margin`, killed. The test now uses a 2300 ms preference,
  because any bound at or below the 2 s margin refreshes on every read.
- **Medium #7:** I-K9's caller is inert, since no preference is ever set.
  I-K9 is back to UNBUILT. Its mutant and `I-CS2-raw-preference` were
  removed, because the HIPAA floor cannot be told apart from the raw
  preference under the margin.
- **Low #8:** HEAD's `get_object` leg mapped 503 to 404. Fixed.
- **Owed:**
  - #4: shard-map lag after a split, and `ShardNotFound` retried to the
    deadline;
  - #5: a rolling upgrade's `UnknownTag`;
  - #6: refresh queueing, and a hydrator lag over the budget turning object
    reads into 503s (unmeasured);
  - FUSE reads, which are `Object` reads.

**Verdicts:**
- **I-CS2 → WIRED, not ENFORCED.** The binding gate passes, but the
  lemma has a known violation.
- **I-K9 stays UNBUILT.**
- The gate reads 12 ENFORCED / 19 WIRED / 14 UNBUILT.

**Checks re-run after the fixes:**
- every I-CS2 mutant was re-killed against the reworked test;
- the `@lemma:I-CS2` scenario passes;
- `make` is below.
- `make` rc=0 after the fixes (2026-12-22).

**Tier 2 red after #513 (2026-12-22): a scenario contradicted I-CS2.**
Push run 50952809465 on `99c12375` failed 16 of 418 scenarios.
- One was real: "6-node EC read fails when 3 fragments are unrecoverable"
  (`chunk-storage.feature`). Killing 3 of 6 nodes also takes the metadata
  Raft groups below quorum. node-1's store can then not be confirmed
  within the bound, so the object read floor answers 503 before the
  chunk layer is reached. That 503 is I-CS2's honest answer
  (`.unavailable`), so the **scenario** was the wrong layer, not the code.
- The other 15 were a cascade: the failed scenario left a node down, and
  the next "Given a 6-node kiseki cluster" steps could not scrape it.
- **Fix:** before the kill, node-1 lists the bucket. A listing reads names
  only, so it confirms node-1's store without caching a chunk. The GET
  after the kill, inside the bound, then fails on fragments. A GET or a
  HEAD as the primer was tried first; both cache the chunk, and the later
  read succeeded.
- **Checks:** the scenario passes alone. The full suite locally gave 416
  of 418. The two failures were the known throughput p99 flake
  (`multi-node-raft.feature:273`) and the 7-node drain cluster missing
  its 60 s health deadline under load. Both pass when re-run alone.

**I-CS2 → ENFORCED attempt (first parked on branch
`parity/i-cs2-enforced`; the outcome is the next entry).** It closes review #1: the read now confirms the control plane
(a ReadIndex on the control group, then local apply), and for a
namespace still unknown, the bootstrap shard, before answering absent.
The unit test and two mutants are killed, and `make` passed. The
re-review (2026-12-22) kept ENFORCED withheld on:
- **N1:** writes fall back to `ns.shard_id` when the shard map has no
  entry, but reads confirm only the mapped shards. Fix: add `ns.shard_id`
  to the read set.
- **N2 (inferred, not run):** on 4 or more nodes, a node that is not a
  member of a shard has no leader for it, so every object read there
  answers 503 once its confirmation goes stale. This would also apply to
  #513. A 4+-node check comes next.
- **#4** (split lag) is not closed by the control confirmation:
  `RecordSplit` does not update the gateway map. It is inert while
  `storage_admin.rs` refuses splits of namespace-mapped shards.
- **Gate gap:** `run-mutant.sh` runs only `<ID>.patch`, so the variant
  patches are evidence by hand, not gated.

**I-CS2 → ENFORCED (2026-12-22).** The parked attempt's findings were
settled as follows:
- **N1 fixed.** `namespace_read_shards` now always includes the
  namespace's own shard. Test
  `an_object_read_confirms_the_namespace_shard_as_well_as_the_mapped_ones`
  went red first, and mutant `I-CS2-own-shard-unconfirmed` is killed.
- **N2 refuted, by a run.** Under D28g stage 1 the shard leader makes
  every non-voter a learner about every 500 ms
  (`raft_shard_store.rs:2326`). A learner receives AppendEntries, learns
  the leader and hydrates. "Distributed multi-shard S3 writes forward to
  the shard leader (GH #111)" reads 60 objects from node-2 across a
  6-shard, 6-node namespace, where node-2 is a learner for about half the
  shards, and it passed with the floor in place. What remains is a window
  of up to ~500 ms after a namespace is created, during which such a read
  answers 503. That is liveness, recorded on the row.
- **Re-check gap closed.** Test
  `a_namespace_learned_during_the_bootstrap_confirm_meets_its_own_floor`
  covers it, and mutant `I-CS2-recheck-skipped` is killed.
- **#4 (split lag)** stays a residual on the row. It is inert while
  splits of namespace-mapped shards are refused; whoever allows them must
  update the gateway map first.
- **Full suite (local, rebased on #514):** 413 of 418. All five failures
  pass when re-run alone: two drain scenarios, the GH #255 restart
  catch-up, and two single-node servers whose S3 port missed its 30 s
  start. The run before the floor's control step had two such load
  failures. Tier 2 on `main` after merge is the arbiter.
- **Verdict:** the binding gate passes. The confirmations are the
  bridge's `hserve` premise, and no known violation remains, so I-CS2 is
  ENFORCED. The gate now reads 13 ENFORCED / 18 WIRED / 14 UNBUILT.

**I-V3 bridge (2026-12-22): Proven, still WIRED.**
`BridgeViewPinKernel.bridge_I_V3` proves `I_V3` conditionally.
- It restates `SatisfiesIV3ReadFloor`, `rfl`-linked to the unit's
  `Spec.lean`.
- Its premise: the required position the floor checks covers every write
  the reading client acknowledged on the key's shard. In code, that
  position is the leader's read barrier, which incorporates every acked
  intent.
- `covers_mono` (a prefix's coverage carries to every longer prefix)
  finishes it.
- `make verify-lean` rc=0: 159 replayed declarations, 0 sorryAx, axioms
  ⊆ {propext, Quot.sound}; 26 predicates `rfl`-linked; nanoda replay
  passed. Bridge count 65 → 66.
- The module docstring's "I-V3: not supported" verdict dated from before
  the unit had `posix_read_floor_met`; it is replaced.

ENFORCED is withheld. Three owed items from the I-V3 review break the
premise or bypass the floor, and the gate counter does not move:
- **(M3)** the node-local `dir_index` fast path in `lookup_by_name`;
- **FUSE** reads are ungated
  (`specs/escalations/2026-12-22-fuse-writes-fast-acked-and-reads-ungated.md`);
- **recovery threshold:** it uses the cluster size frozen at spawn, which
  is too low while a drain's promoted learner makes RF+1 voters. The
  barrier can then miss an acked intent.

Next for I-V3: M3 first, because it is node-local and testable in the
gateway.

**I-V3 blockers M3 and the drain recovery threshold fixed (2026-12-22).**
- **M3.** `NfsContext::lookup_by_name` served a non-empty regular
  `dir_index` hit without asking the replicated name index. A rebinding
  by another surface (an S3 PUT of the same key) was therefore invisible
  to POSIX reads, even after the read floor had applied it. Fix: when the
  replicated binding names a different composition, it wins. A replicated
  miss still serves the local entry, because an NFS rename binds the new
  name only locally (a tracked gap). As a result, a delete through another
  surface after a local rename is not seen; that is recorded on the row.
  Test red first; mutant `I-V3-local-binding-served` is killed.
- **Recovery threshold.** `ShardCommitter` sized its gather
  (`N − min_acks + 1`) from the voter count frozen at spawn. During a
  drain's RF+1 window, a 2-view gather could miss an intent acked by the
  other 2 of 4 voters, which breaks `bridge_I_V3`'s premise. Fix:
  `with_live_cluster_size` reads the live Raft voter count, never below
  the placed count. Test red first (by compile, then by assertion under
  the frozen-size mutant `I-V3-recovery-size-frozen`, which is killed).
- **Remaining blocker:** FUSE reads are ungated (escalation). I-V3 stays
  WIRED, and the counter does not move.

**Checks:**
- gateway 707/707 and kiseki-log 301/301 pass;
- scenarios pass: drain-to-learners, drain-abort, I-A2 audit export, and
  the three `@lemma:I-V3`.

**Full suite with M3 (local):** 416 of 418. One failure is a single-node
server start timeout. The other is the drain-to-learners scenario's
fragment check, which reported **no** fragment of any of its 30 chunks on
any node but node-2. It failed in the last three full local runs, and
passes alone and on CI.
- The empty set means the step's chunk ids were not found on any node,
  not that evacuation was slow.
- Owed: rerun the full suite with `KISEKI_HARNESS_LOG_DIR` to capture
  server logs.

**Tier 2 on `main` red after #516** (run 50983385318, 417/418):
- The I-A2 audit-export scenario got 403. The cross-tenant opt-in takes
  effect only once its downgrade audit record commits, and a failed first
  append retries every 5 s.
- The step now waits up to 30 s while the answer is that refusal. This is
  a test-layer race, not a regression from #515 or #516.

**I-V3 FUSE blocker: architect default recorded (2026-12-22).** The
escalation's "surface field on the native proto" would break the
postcard native wire across versions. The POSIX surface rides on
`_posix` method names on the tcp-framed transport instead. Details are in
`specs/escalations/2026-12-22-fuse-writes-fast-acked-and-reads-ungated.md`,
"Architect default". Implementation is next. It needs an adversary review
before merge, because it touches the durability (fast-ack) path.

**I-V3 FUSE verbs built; ENFORCED withheld by adversary review (2026-12-22).**

**What was built:**
- Server: tcp-framed `put_object_posix` (never fast-acked) and
  `get_object_posix` (POSIX read floor), via
  `ServerImpl::put_object_as` / `get_object_as`.
- Client: `NativeRemoteGateway` picks the verb by surface, and FUSE reads
  are now `ReadSurface::Posix`.
- Tests and mutants:
  - `native_posix_verbs_are_not_fast_acked_and_meet_the_read_floor`
    (red first: `UnknownVerb`), with mutants `I-V3-fuse-put-fast-acked`
    and `I-V3-fuse-get-unfloored`;
  - `fuse_reads_are_posix_reads` (`I-V3-fuse-read-object`);
  - `posix_surfaces_use_the_posix_verbs`
    (`I-V3-fuse-client-object-verb`, run by hand because it needs
    `--all-features`).
- Found on the way: since #513, `src/fuse_daemon.rs`, the `kiseki_client`
  binary and two FUSE integration tests had not compiled under the `fuse`
  feature. #513's `read_staleness_pref_ms` sweep never reached them,
  because neither `make` nor `feature-matrix.yml` builds `kiseki-client`'s
  features; the matrix also runs only on manifest changes. They are fixed.
  The CI gap is owed.

**Review verdict: not ENFORCED.**
- **F1 (High; a regression from #517's M3) — fixed here.** `mv A B` over
  an existing `B` read back the old `B`. Rename unbinds only the old name
  in the replicated index, so `B` stayed bound to the overwritten
  composition, and M3 preferred that differing binding. Rename now also
  unbinds the target. Test
  `a_rename_over_an_existing_name_resolves_to_the_renamed_file`.
- **F2 (High; pre-existing in election recovery, now on the read path) —
  a blocker for ENFORCED.** The intent fan and the recovery gather both
  use the *current* voters, and `remove_member` hands off no intents.
  Example: an intent acked on {B, C} with the leader missing it; then a
  drain promotes D and removes C. The intent now lives only on B, and a
  gather of {A, D} meets the threshold. The barrier then passes without
  it, so `bridge_I_V3`'s premise fails. This is inferred and has not been
  reproduced.
  - **Architect default:** a drain incorporates the removed voter's
    pending intents (a recovery round on the shard leader that includes
    the leaving voter) before `remove_member`. Owed, as the next I-V3
    item.
- **F3 (Medium) — scope.** FUSE over HTTP (`RemoteHttpGateway`, shipped in
  the release binary) is S3 underneath: its writes are fast-acked and its
  reads are object reads. ENFORCED needs it refused or scoped out of the
  row. It is recorded in the FUSE escalation.
- **F4 (Low) — fixed.** The escalation named two verbs that were never
  built; corrected.
- **The reviewer corrected the framing on two points:**
  - `I_V3` constrains only `.ackIntent` (fast-acked) writes, so making FUSE
    writes synchronous moves them under I-CS1, not I-V3. The read gating
    is what I-V3 needs.
  - In production a follower's POSIX write is forwarded by the wired
    `AppendForwarder` and committed before the ack. The proxy refusal is a
    fallback.

**Counter:** unchanged at 13 / 18 / 14.

**FUSE verbs and F1: evidence (2026-12-22).**
- The F1 fix is falsified by mutant `I-V3-rename-target-bound` (killed).
- Full local Tier 2: 418 scenarios, 415 passed, 3 failed. All three pass
  when run alone, so they are load flakes:
  - "Quorum loss makes shard unavailable for writes";
  - "Write latency within SLO";
  - the drain-to-learners scenario, whose fragment check failed again with
    an empty held set for all 30 chunks.
- The drain failure is still owed. `KISEKI_HARNESS_LOG_DIR` captured the
  node logs, but at the default level no log line names a chunk id, so the
  rerun needs `RUST_LOG=debug` for that scenario under full-suite load.

**I-V3 F2: architect default, seal before voter removal (2026-12-22).**

**What the code does today:**
- `intent_put` (`intent_sync.rs::build_intent_dispatcher`) acks for any
  node, including one that is draining or already removed.
- The fan and the recovery gather both use the current voters.

So an ack quorum that includes a voter later removed falls outside the
`N − min_acks + 1` overlap argument once the configuration is stable.
ADR-047 O2 requires gathering from old and new configurations only
while the change is in flight; it is silent afterwards. This default
extends O2 and does not contradict it.

**The default:**
1. **The seal.** An intent store can be **sealed**. The flag is durable,
   in the store. A sealed store refuses `intent_put` (a non-ack) but
   still serves gathers. The check and the store write are atomic with
   respect to the seal.
2. **Seal and gather.** A new aux tag, `intent_seal_and_gather`, seals
   the store and then returns its pending set. A new tag name rather
   than a payload change, for the same postcard reason as the FUSE verbs.
   An older peer answers `UnknownTag`, which fails closed: the removal
   is not made.
3. **Before a removal.** Before `DrainStep::Remove(n)`, the shard leader
   runs a round that:
   - seals `n` and gathers its pending set;
   - gathers the other voters to the usual threshold;
   - restores the union, then drains it, as the read barrier does.

   Only then does it call `remove_member`. If `n` cannot be sealed
   (unreachable), the step fails and retries on the next tick.
4. **Liveness cost.** Draining an unreachable node stalls until it is
   reachable again. This is owed: an operator force-path needs an
   analyst decision on what it may lose.

**I-V3 F2: the seal is built (2026-12-22).**

**What was built:**
- `kiseki-log::intent_seal::SealableIntentStore` wraps every shard's
  intent store, Fjall and in-memory alike.
  - It refuses `submit_batch`, which both ack paths use, once sealed.
  - The seal is durable through a marker, `<shard>/intents.sealed`.
  - It is ordered after every in-flight ack by an async RwLock.
  - Recovery restores (`put`/`put_batch`) are not refused.
- New aux tag `intent_seal_and_gather`; a store that cannot be sealed
  answers `ParseError`, through the trait's default
  `seal_and_pending → NotSealable`.
- `RaftShardStore::seal_and_remove_member`, for a voter:
  1. seal it and gather its view;
  2. park the view in the shard's `ReadRecovery::sealed_views`, which
     every round adds through `add_sealed_views`;
  3. run `leader_read_barrier`;
  4. only then `remove_member`.

  A learner is removed directly. The drain driver's `Remove` now calls it.

**Evidence:**
- Tests:
  - `a_sealed_store_refuses_acks_and_stays_sealed_across_a_reopen`;
  - `dispatcher_seal_and_gather_ends_the_replicas_acks`;
  - `a_round_counts_a_sealed_voters_view_once`;
  - drain BDD step "node-2's intent stores were sealed before its
    removal" (passes).
- Mutants killed:
  - `I-V3-seal-unchecked`;
  - `I-V3-seal-not-durable`;
  - `I-V3-sealed-views-dropped`;
  - `I-V3-unsealable-seals`;
  - `I-V3-drain-unsealed` (BDD).
- **Not reproduced:** the stranded-intent sequence itself (an intent acked
  without the leader, then the removal). No in-process multi-node
  `RaftShardStore` harness exists, so the end-to-end F2 falsifier is
  owed.

**Owed:**
- An aborted drain leaves the node's stores sealed. That is safe, but it
  costs that voter's acks until the stores are unsealed; unsealing on
  abort needs a decision.
- A drain of an unreachable voter stalls; see the default above.

**F3 decision, by ADR-047 F-3 ("FUSE never fast-acked"; the earlier ADR
wins):** a FUSE mount over `RemoteHttpGateway` is refused at startup,
with an error naming the native transport. It is not scoped out of
I-V3. This is the next item.

**F2 seal: adversary review (2026-12-22).**

Verdicts:
- (a) ack paths: holds;
- (b) seal ordering: holds;
- (c) parked views: partial (F-A);
- (d) leadership change: holds, conditionally;
- (e) acks after the barrier: holds; the `need` arithmetic meets every
  post-seal quorum;
- (f) other membership changes: holds; `drain_driver` is the only
  production removal;
- (g) liveness: the recorded note understated it (F-B).

Findings:
- **F-A (High): fixed here.** A parked view could outlive its node's
  removal: the entry was cleared only on the success path. That view
  then counted toward the threshold.
  - Example: V' = {a, b, c}, `min_acks` = 2, `need` = 2. The leader's view
    plus a parked n meet `need` and miss an intent acked on {b, c}.
  - `add_sealed_views` now counts a parked view only for a live voter.
    The entry is dropped after any removal attempt that leaves the node
    a non-voter. The test `a_round_counts_a_sealed_voters_view_once` gains
    the removed-voter case.
- **F-B (Medium): owed, with an architect default.**
  - The coalescer refuses the whole batch when its local `submit_batch`
    fails, so a sealed node's gateway refuses every write to that shard.
    Between the seal and the removal, the remaining voters then run with
    no fault tolerance.
  - **Default:** a `Sealed` local refusal counts as zero local copies, and
    the fan proceeds. A sealed store is a refusal, not a fault.
- **F-C (Medium): owed.** There is no unseal. The marker survives
  `retire_shard`, so a node re-added to a shard, or one whose drain was
  aborted, opens sealed for good.
  - **Default:** remove the marker when a shard is retired or recreated on
    the node, and when a drain is aborted. That removal is only safe for a
    node that is no longer a voter, or once a recovery round has
    incorporated its view.
- **F-D (Low): owed.** If `persist_marker` fails after `File::create`, the
  store is not sealed in memory but opens sealed after a restart.
- **F-E (Low): owed.** A leader built without the seal still removes
  voters unsealed during a rolling upgrade.

I-V3 stays WIRED. ENFORCED still needs:
- F3 (FUSE over HTTP refused);
- the end-to-end F2 falsifier, which needs an in-process multi-node
  harness.

**F2 seal: evidence after F-A (2026-12-22).**
- Mutant `I-V3-parked-nonvoter-counted` is killed. A first draft of it was
  "killed" only by a compile failure; it was rewritten so that it builds.
- `I-V3-sealed-views-dropped` was regenerated for the new signature.
- Full local Tier 2 before the F-A fix: 418 scenarios, 417 passed. The one
  failure was the drain scenario's cluster start: node-5 was not ready
  within 60 s under load, the known start flake. That scenario passes
  alone with the seal.
- `make` rc=0. Lemma gate unchanged: 13 / 18 / 14.

**I-V3 F3 closed: FUSE over HTTP refused (2026-12-22).**
- `kiseki-client mount` with an `http(s)://` endpoint now exits 1 with an
  error naming ADR-047 F-3 and I-V3, whatever features are built in.
  Before, it mounted over the S3 listener: fast-acked writes and object
  reads.
  - The check is `fuse_fs::fuse_endpoint_refusal`; the test is
    `a_fuse_mount_over_http_is_refused`; mutant `I-V3-fuse-http-mounted`
    is killed.
  - Checked by hand: the binary built with `fuse,remote-http,native`
    refuses with exit 1.
- The e2e perf-baseline mounts (`tests/e2e/test_perf_baseline.py`, three
  sites) moved to `kiseki://kiseki-node1:9103`, which the 3-node compose
  stack serves. **Not run:** Tier 3 has not run since 2026-05-05.
- `docs/guide/fuse-mount.md`, `docs/api/cli.md` and
  `docs/operations/performance.md` were updated.
- **Residual:** the library can still build `KisekiFuse` over
  `RemoteHttpGateway`; the cross-protocol BDD steps in `gateway.rs` do so.
  This is not a shipped surface.
- **I-V3 stays WIRED.** All the row's blockers are now closed: M3, the
  threshold, FUSE, F1, F2 and F3. ENFORCED is still withheld on the
  missing end-to-end F2 falsifier: an intent acked without the leader,
  then the removal of a voter that held it. That needs an in-process
  multi-node `RaftShardStore` harness, which is the next item.

**I-V3 → ENFORCED (2026-12-22), pending a final adversary check before
merge.**

- **Correction.** The F2 entries above say no in-process multi-node
  `RaftShardStore` harness exists. That was wrong:
  `crates/kiseki-log/tests/intent_put_and_fan.rs::spawn_durable_node` is
  one, and I had not looked.
- **The end-to-end F2 falsifier:**
  `crates/kiseki-log/tests/seal_before_removal.rs::a_removed_voters_acked_intent_is_in_the_log_before_it_leaves`
  (slow, Tier 2).
  1. Four durable voters.
  2. An intent is put only on two followers, B and C. The test shows the
     tip does not move unprompted.
  3. The leader runs `seal_and_remove_member(C)`.
  4. C is no longer a voter, and the tip has advanced.
- It passed four times locally, about 3.9 s each.
- Mutant `I-V3-removal-unbarriered`, which drops `leader_read_barrier`
  before `remove_member`, is killed on the intended assertion: "C was
  removed while the intent acked on {B, C} was not in the log".
- **The row:**
  - The point now cites the kernel's direct caller,
    `mem_gateway.rs::await_applied`, and `seal_and_remove_member`.
  - Verdict ENFORCED. The gate is OK: 14 ENFORCED, 17 WIRED, 14 UNBUILT.
  - CLAUDE.md and INDEX.md are updated.

**I-V3 ENFORCED: final adversary check (2026-12-22).**

**Verdict:** ENFORCED holds for a cluster where every node runs this build.
No shipped surface gives an `.ok` POSIX read that misses an acked intent.
- Gate binding: sound.
- `drain_driver` is the only production removal.
- Both ack paths are sealed.
- The ancient-intent drop fails closed.
- F-B, F-C and F-D are availability only.

**Corrections applied before commit:**
- The row's caller line citations were stale, on main as well; they now
  match the code.
- The row no longer calls F-E harmless. It states the single-version
  assumption: a leader without the seal removes voters unsealed. No
  release carries the barrier without the seal, and the 2026-06 release
  serves NFS with no barrier at all.
- The falsifier's doc now states what it models (an intent acked at 3
  voters before a promotion) and what it does not prove: the seal itself,
  which unit tests and mutants cover.

**Owed:**
- **POSIX floor hardening (latent).** `await_posix_read_floor` returns
  `Ok` for a namespace this node does not know, and it does not confirm
  the control plane first. `await_object_read_floor` closed both holes for
  I-CS2. This is unreachable today, because NFS and pNFS serve only the
  boot-registered namespace, FUSE reads only its own inodes, and
  `MAPPED_SPLITS_WIRED = false`.
  - **Default:** mirror I-CS2's control-plane and unknown-namespace
    confirmation into the POSIX floor before either of those switches
    changes.
- **The falsifier** should assert the stranded key, not only the tip.

**I-T1 UNBUILT → WIRED (2026-12-22), pending adversary review.**

**Selection.** I-T1 already had a unit and a bridge. Its kernel,
`is_same_tenant_u128`, had no production caller, and the gateway compared
tenants inline at seven sites.

**What was built:**
- `mem_gateway.rs::same_tenant` calls the kernel. All seven sites (read,
  write namespace owner, delete, bind, lookup, list) go through it.
- Test `native::server::tests::a_tenant_cannot_read_another_tenants_object`:
  tenant B, with a certificate matching its own payload tenant, asks for
  A's composition. The test asserts the ownership refusal:
  `Unauthenticated`, "tenant mismatch".
- Mutant `I-T1` (= `I-T1-kernel-bypassed`) is killed.

**Found on the way.** With the compare disabled, the read still fails, at
AEAD: the DEK derivation binds the tenant (I-K4). The kernel decides the
first of two barriers, so the test asserts which barrier refused. A test
that only checked that no data came back would not have killed the mutant.

**Not ENFORCED:**
- there is no `@lemma:I-T1` scenario;
- the bridge's hypothesis concerns client-cache admission, and reading it
  as "FUSE's page cache is filled only from reads that pass this check" is
  an architect mapping;
- S3 still serves every request as the bootstrap tenant (escalation
  2026-12-15, row 1).

**Gate:** 14 ENFORCED, 18 WIRED, 13 UNBUILT.

**I-T1: adversary review (2026-12-22).**

**Verdict:** WIRED holds for the code. The refactor preserves behaviour,
and the kernel is symmetric. Under TLS, a native request binds the
certificate SAN to the payload tenant, so it reaches `same_tenant`.

**Corrections applied:**
- **High: the "two barriers" text was false.** The decrypt cache is keyed
  by chunk id alone, filled by every read and by inline writes, with a 30 s
  TTL. It serves without the tenant-bound AEAD open, so for a warm chunk
  the ownership check is the only barrier.
  - The test now reads as A first, warming the cache.
  - The mutant then hands B A's plaintext ("tenant A only"), and the test
    catches it.
  - The row and this file no longer claim AEAD refuses either way.
- **Two inline compares were missed.** `native/multipart_upload_id.rs` and
  `native/dek_fetch_ticket.rs` now go through `same_tenant` too, so "every
  check in the gateway crate" is true.
- **Cleanups:** the doc comment of `gateway_read_retry_budget` had been
  split by the new helper, and is restored. The duplicate patch
  `I-T1-kernel-bypassed` is removed, leaving `I-T1.patch` regenerated
  against the new helper.
- **Recorded in the row:** the binding holds only under TLS. A plaintext
  cluster's `dev` SAN accepts any payload tenant.

**Owed:**
- **Existence oracle (pre-existing, Medium).** A foreign id is refused at
  once, while a missing id waits out the retry budget; delete behaves the
  same way. Ids are UUIDv4.
  - **Default:** answer a foreign id exactly as a missing one, as the
    write path already does for namespaces.
- Compares outside the gateway were not assessed:
  - `keymanager/tenant_grpc.rs:184`
  - `raft/state_machine.rs:300`
  - `control/shard_topology.rs:479`
  - `iam.rs:220`

**I-T1 ENFORCED attempt (2026-12-22): withheld after adversary review; the row stays WIRED.**

**The scenario.** `native-gateway.feature`, "Native GET — another tenant
cannot read an object by its composition id" (`@lemma:I-T1`), runs on the
spawned mTLS cluster:
1. client-a (the bootstrap tenant org-pharma) writes 4 KiB natively.
2. client-a reads it back, which warms the decrypt cache.
3. Tenant "org-rival" gets its own certificate (SAN
   `spiffe://kiseki/tenant/<id>`) and asks for the same composition id.
4. It is refused: `Unauthenticated`, "tenant mismatch".

**Evidence:**
- Passes locally.
- `verification/run-mutant.sh I-T1`: KILLED. With the kernel bypassed,
  the server handed org-rival all 4096 bytes. That is the gated
  end-to-end falsifier.

**The row keeps its caveats:**
- **Mapping.** The bridge's cache is read as whatever plaintext the
  gateway returns to a tenant. That is an architect reading.
- **Authentication.** It assumes an authenticated principal: TLS binds
  the SAN, while the plaintext `dev` SAN accepts any tenant.
- **Single-tenant surfaces.** S3 and NFS serve as the bootstrap tenant.

**Gate:** 15 ENFORCED, 17 WIRED, 13 UNBUILT.

**I-T1 adversary review of ENFORCED (2026-12-22): withheld.**

**Verdict: does not hold.** The native path is correctly enforced, and the
scenario fails for the right reason:
- the SAN binding is checked under TLS;
- the asserted refusal is the gateway's, not the interceptor's;
- the warm cache is shared on node 1.

The bridge's `hfill`, however, needs the acting tenant to be the recipient,
and two counterexamples break that.

**1. S3 (High; escalation 2026-12-15 row 1, still open).**
- The S3 listener (`listener_tls`) admits any certificate the cluster CA
  signed.
- Every handler then acts as `fallback_tenant`.
- So org-rival, holding the same tenant certificate, can GET org-pharma's
  object from the `trials` bucket over S3. The check runs as
  (bootstrap, bootstrap).
- NFS follows the same logic; its listener has not been traced.

**2. pNFS DS write buffer (Medium).** `op_read_ds` serves
`write_buffers.read` before any gateway read. Today that buffer holds
bootstrap-tenant data only, so the row's mapping is wrong but nothing
leaks.

**Also noted:**
- `comp.tenant_id` is the namespace owner. Native `init_multipart` lacks a
  namespace-owner check (D35), so tenant B can plant parts in A's object.
  That is an integrity issue.

**Recorded state:**
- The row stays WIRED; the scenario stays as its evidence.
- Gate: 14 ENFORCED, 18 WIRED, 13 UNBUILT.

**Architect default (owner may reverse).** S3 and NFS are single-tenant
surfaces serving the bootstrap tenant until escalation row 1 lands per-request
authentication. On a TLS cluster their listeners refuse a client
certificate whose SAN names any other tenant (`roles::tenant_identity`),
mirroring the fabric listener's role check. A certificate naming no tenant
is unchanged; that is row 1's remaining gap, an (N) matter rather than one
tenant reaching another.

Next item: build that refusal, then re-attempt ENFORCED with an S3
cross-tenant step added to the scenario.

**I-T1: S3/NFS/pNFS DS refuse another tenant's certificate; ENFORCED
(2026-12-22), pending adversary review.**

**The architect default is built:**
- `kiseki-transport` `roles::single_tenant_surface_admits`: a
  certificate that carries any `spiffe://kiseki/tenant/` URI must name
  exactly the bootstrap tenant.
- A `SingleTenantClientVerifier` and
  `TlsConfig::server_config_for_single_tenant_surface` carry that check.
- The runtime's `single_tenant_listener_tls` serves S3 and NFS. The pNFS
  DS reuses `nfs_tls`.

**Evidence:**
- **Unit test** `a_single_tenant_surface_refuses_another_tenants_certificate`
  covers:
  - bootstrap: admitted;
  - no tenant: admitted;
  - another tenant: refused;
  - two tenants: refused;
  - non-canonical: refused;
  - garbage: refused.
- **The scenario** gains two steps: "tenant org-pharma reads the object
  over S3", which shows the path is live, and "tenant org-rival cannot
  read the object over S3". It passes.
- **BDD mutant `I-T1-s3-any-tenant`** (S3/NFS listeners back to the
  unchecked config): KILLED on the S3 step, with org-rival reading 4096
  bytes. Run by hand to confirm the step.
- No BDD step presents a non-bootstrap tenant's certificate to S3 or NFS
  (grep).

**Row flipped to ENFORCED** with its assumptions stated:
- TLS is configured.
- A tenant's certificates name it. A tenant-less certificate is still
  served as the bootstrap tenant (escalation row 1, an (N) matter).

Gate: 15 ENFORCED, 17 WIRED, 13 UNBUILT.

**I-T1: review of the single-tenant listeners (2026-12-22).** The fix
closes the S3 counterexample. The review raised these findings:

- **High: a TLS cluster could still serve NFS and the pNFS DS in
  ADR-038's plaintext fallback.** The runtime passed a literal tenant
  count of 1, so §D4.2.4's "reject if `tenant_count > 1`" never fired. The
  BDD harness also ran every mTLS cluster that way.
  - Architect default, implementing the ADR: a TLS cluster admits tenants
    by certificate at any time, so its tenant count is unbounded at boot.
  - `nfs_listener_tenant_count(true)` is therefore `usize::MAX`, and the
    fallback is refused.
  - Without TLS the count is 1, since no request carries a tenant binding.
  - The harness drops the flags on mTLS clusters. The TLS compose file
    never set them.
- **Medium: the NFS and pNFS DS refusal was untested.** The scenario now
  makes TLS handshakes to both ports. It expects org-pharma admitted and
  org-rival refused.
- **Medium: the I-Auth1 mutant no longer covered S3, NFS or the DS.** It
  now drops the CRL in `server_config_for`, which every listener builds
  through. The stale `runtime.rs:263` citation is fixed.
- **Low:** a unit case was added for a tenant URI beside a cluster role
  URI (refused). The rival S3 step still accepts any failure; the owner
  step offsets that.

**Results once built:**
- The full BDD run on the first commit: 418/419. The failure was the
  drain scenario at cluster start (the known load flake).
- The new code passes its unit test and the scenario.
- Mutant `I-T1-nfs-plaintext-count` was KILLED by hand: "a TLS cluster
  served plaintext NFS".
- Mutant `I-T1-nfs-any-tenant` was KILLED on the NFS/DS step, run by
  hand.
- `run-mutant.sh I-Auth1` was KILLED on the S3 revoked step.

**I-T1: third review (2026-12-22).** No High findings. The NFS fix is
complete on the TLS path; mTLS scenarios are unaffected (none use NFS
besides the new pair).

**Fixed in this pass:**
- The parity entry still said the mutants were unrun. It now records the
  results.
- "Implementing §D4.2.4" overstated the change. The ADR bounds a
  per-namespace tenant count, which nothing tracks. The code reads "TLS
  configured" as "more than one tenant", which is an architect reading.
  - A plaintext cluster with several tenants is not refused.
  - Such a cluster has no tenant binding at all (the `dev` SAN), so it is
    outside the row's TLS assumption.
- The call site was unwitnessed. It now calls `nfs_security_gate`, which
  the unit test exercises; reverting the count inside it is mutant
  `I-T1-nfs-plaintext-count`.
- The DS assertion is now evaluated: both listeners are checked before
  asserting.
- `tls_admits` times out connect and handshake as a harness error,
  never as a verdict.
- `docs/api/environment.md` now documents the refusal.

**Owed:**
- ADR-038's other startup check (pNFS enabled and `tenant_count > 1`
  and DS rate limiting off → refuse) has no code.

**I-T1 verification after the third review's fixes (2026-12-22):**
- **Full BDD on the branch, with the mTLS harness change:** 418/419.
  - The one failure was the drain scenario's 7-node cluster start. This
    is the same load flake as the previous run, and the scenario passes
    alone.
- **Unit tests:** pass.
- **The `@lemma:I-T1` scenario:** passes.
- **Mutants, re-run by hand on the refactored code:**
  - `I-T1-nfs-plaintext-count`: KILLED ("a TLS cluster served plaintext
    NFS").
  - `I-T1-nfs-any-tenant`: KILLED, with org-rival admitted on both NFS
    and pNFS DS.
- `make` passes.
- **Gate:** 15 ENFORCED, 17 WIRED, 13 UNBUILT.

**Next item: I-L4.** It is the only WIRED row with a unit and a bridge.
The open items are:
- the boundary is not the kernel's decision: `is_delta_gc_eligible` has
  no caller;
- the prune path checks no pin.

**I-L4: architect plan to reach ENFORCED (2026-12-22).**

**Findings, read-only, by the architect agent:**
- **Consumers.** On a shipped shard the registered consumers are the
  hydrator (`hydrator_registry.rs:218`, `:288`) and one production view
  per node on the bootstrap shard (`stream_processor.rs:237`, reporting
  `view:<id>`).
- **Floor.** The leader's gather folds each voter's consumer list into
  one floor (`raft_shard_store.rs` `node_floor`). The replicated
  watermark is a single `hydrator` key, so `gc_boundary` is a minimum
  over one element.
- **The decision** is the round `watermark_advance_decision`, which
  calls I-X3's verified `watermark_admits` once per voter floor. The
  fold is unverified.
- **Audit** is push-only: no audit consumer exists.
- **Pins** are unbuilt (#333, D27d). `acquire_pin` has only test
  callers.
- **Stale citation.** The row cites `openraft_store.rs:1106`, but
  `gc_boundary` is now at `:1284`.

**Plan:**
1. **S1. Fix I-V1 F2.** A node answers a gather with `None` until every
   view it tracks has reported its persisted watermark.
2. **S2. Change the round.** Admit with `watermark_admits` against every
   consumer of every voter. Retire the fold.
3. **S3. Lean.** Add `bridge_I_L4_consumers` beside
   `bridge_I_L4_retention`, modelled on `boundary_below_voters`. Its
   hypotheses: each derived view has a reported consumer at or below its
   `w`; pins are empty (D2); `b' ≤ auditW` (D1). Run `make verify-lean`.
4. **S4. Scenario and mutant.**
   - A test knob pauses a node's view processor.
   - A new `@lemma:I-L4` scenario: the boundary stays at or below a held
     view's watermark, and the view resumes.
   - `I-L4.patch` becomes "admit against the hydrator only".
5. **S5. Row.**
   - Point: `raft_shard_store.rs::watermark_advance_decision` and
     `shard_kernel.rs::watermark_admits`.
   - Then run `lemma-obligations` and an adversary review.

**Architect defaults (owner may reverse):**
- **D1.** On a shard delta log, `auditW` maps to the log tip. Every E_sec
  class on the shard path is recorded through route (a), at the effect,
  into the audit log rather than the shard log. D29d(b) already binds GC
  to capture. Owed: an analyst confirmation that no shard-path class uses
  route (c). If one does, I-A4 blocks I-L4.
- **D2.** The pin conjunct may hold vacuously under ENFORCED while pins
  are unbuilt, on three conditions:
  - the hypothesis is named in the row;
  - `acquire_pin` stays test-only;
  - when #333 builds pins, they register as consumers (D27d), so the
    same kernel check covers them.
- **D3.** A stranded view (I-V1 F1, never reported) is outside the
  map's `derived` set. That is I-V1's breach; the rebuild is owed.

**Risk to check in S2.** A view on a node that does not vote on its
source shard is never gathered, so prune can pass it. The bootstrap view
runs on every node, so this applies whenever the bootstrap shard has
fewer voters than nodes. This must be checked.

**I-L4 S2 risk, checked (2026-12-22).**

**Membership.** The bootstrap shard is created with no placement, so
`voter_peers` makes every peer a voter, and on a fresh cluster each
node's view is gathered.

**The gap.** It covers members that are not voters:
- learners, including the caught-up learners of a drain;
- views on a learner's local replica, which the voter-only gather never
  asks, so prune can pass them.

**Architect default (D4).** The round gathers every member that holds a
replica: voters plus the learners from `membership_view`. A missing
answer from either skips the round. Learners are transient (drain
catch-up), so the cost is delayed pruning only. A drained node leaves
membership and exits, taking its view with it.

**Scope.** Views exist in production only on the bootstrap shard
(`runtime.rs` `create_view`), so no non-member node runs a view of a
shard.

**I-L4 plan revised (2026-12-22): read D27a before building.**

The architect agent's plan treated the `kiseki-view` stream processor's
`view:<id>` consumers as the lemma's derived views. Under D27a = (a)
(owner, 2026-12-21; reconciled in "I-V1 reconciliation") the shipped
read-path view is the composition store plus the per-shard hydrator, with
the hydrator's applied position as its watermark. So `derived(s)` maps to
the hydrator of every member holding a replica of `s`. The `NoopHandler`
view loop is not on the read path; its retirement is owed.

`I_L4`'s five conjuncts on the shipped path:
1. **Derived views.** The round admits with `watermark_admits` against
   each gathered member's floor, which is at most its hydrator. The hole
   is learners (D4).
2. **Live pins.** Vacuous (D2).
3. **Audit.** The tip (D1).
4. **Quorum.** `AdvanceWatermark` is a Raft-committed proposal.
5. **Transferable base.** ADR-040 §D6.2, built in Phase 28b.

**Revised steps:**
- **S1 dropped.** It concerned the view loop's restart race, which is
  not a derived view under D27a.
- **S2' (code).** Gather voters plus learners (D4). Keep `node_floor`:
  the view loop's entries only lower a floor, which is conservative.
  Red-first unit test on the member set; the mutant gathers voters only.
- **S3 (Lean).** A bridge `bridge_I_L4_members` carrying conjunct 1
  from `SatisfiesIX3Admits` over every member's hydrator. Conjuncts 2–5
  are named hypotheses.
- **S4 (BDD).** An `@lemma:I-L4` scenario in which a learner's hydrator
  lags while the voters advance. The boundary must not pass it.

**I-L4 WIRED → ENFORCED (2026-12-22), pending adversary review.**

**A live defect, found and fixed.** ADR-026 makes every node outside a
namespace shard's 3 voters a hydrating learner. The watermark round
gathered voters only, so on any cluster of 4 or more nodes pruning passed
learners' hydrators.
- Confirmed: with the voter-only gather, the new scenario's paused
  learner had to install a shard base.
- Fix: `round_members` gathers voters and learners (D4).
- Unit test `the_round_gathers_learners_as_well_as_voters` was red
  first.

**Lean.** `bridge_I_L4_members` in `BridgeLogShardKernel.lean`:
- It carries the views conjunct from `SatisfiesIX3Admits` over every
  member's reported position.
- It names the other four conjuncts as hypotheses: D2 (pins), D1
  (audit), quorum, and a transferable base.
- It has a non-vacuity witness, `witness_members_admit`.
- `make verify-lean` passed with 161 audited theorems and the
  independent replay.

**Scenario.** "Pruning never passes a learner's hydrator"
(`@lemma:I-L4`) runs on its own 4-node fast-watermark cluster:
1. The learner of a 1-shard namespace is paused.
2. Five writes go through the shard leader, and the rounds run.
3. The learner resumes.
4. It catches up by replay, with no base install and no halt.

It passes. `I-L4.patch`, which gathers voters only, was killed by hand on
that assertion ("node-4, a learner, installed a shard base").

**Row.**
- Point: `watermark_advance_decision`, `watermark_admits` and
  `round_members`.
- Bridge: `bridge_I_L4_members`.
- `bridge_I_L4_retention` stays replayed, but its three-way kernel has no
  caller.

**Gate:** 16 ENFORCED, 16 WIRED, 13 UNBUILT.

**I-L4 adversary review (2026-12-22).**

**Verdict:** the safety change holds. `hderived`, `hpins` and `hquorum`
hold, and the cited lines are correct. ENFORCED was not earned before
the following fixes.

- **F1 High (progress): a dead node stalled pruning on every namespace
  shard.** Under D28g stage 1, every configured non-draining peer is a
  permanent learner of every shard.
  - D4's statement "learners are transient" was **wrong** and is
    withdrawn.
  - Mitigated: the round runs as its own task, at most one in flight per
    shard (`spawn_watermark_round`).
    - The unit test `a_round_waiting_on_an_unreachable_member_does_not_block_its_caller`
      shows the round starts in under 500 ms while the gather waits
      3 s.
    - Mutant `I-L4-round-inline` was killed: "starting the round
      blocked for 3.0s".
  - The unbounded log growth until a drain is escalated:
    `specs/escalations/2026-12-22-a-dead-node-stalls-pruning-on-every-namespace-shard.md`.
    The architect default keeps the safety rule; the invariant's text
    says a stalled consumer blocks GC.
- **F2 High: D1 contradicted `theorem.md:350`.** The table said route (c)
  for topology changes.
  - Resolution: the owner's 2026-12-21 decision, ADR-057 R1 rev 4, moved
    every topology change to route (a) at request. The parity file
    already says "I-A4 is not needed for topology history".
  - So D1 rests on that owner decision. The stale layer was
    `theorem.md`'s table row, now updated to (a), noting the history.
  - In code, a split records through `audited(...)` on the control log.
  - Merges are refused (`MERGE_COPY_AND_RETIRE_WIRED = false`), and
    `RecordMerge` needs the wrapper before that changes.
- **F3 Medium: the bridge's member set is static.** The docstring now
  says so. A member added between the gather and the commit joins through
  the transferable base.
- **F4 Medium: the scenario checked safety only.** `/cluster/shards/{id}/leader`
  now reports `gc_boundary`. The scenario asserts that the boundary
  advances past its value at the pause once the learner catches up.
- **F5 Low:** wording. The `missing_members` field and the decision doc
  are updated. `gather_voter_hydrator_positions` keeps its name.
- **Checks after the fixes (2026-12-22).**
  - Full BDD on the pre-fix commit: 417 of 420 passed.
    - The three failures were the mTLS retention-hold forward, the drain
      fragment check and the restarted node-6 under inline volume.
    - On the fixed tree all three pass when run alone.
    - The restart failure matches F1: the inline round's 3 s wait
      per shard on a dead node.
  - `@lemma:I-L4`: 3 of 3 pass, including the progress assertion.
  - New mutant `I-L4-round-never-advances` (the decision always skips):
    killed with "the boundary stayed at 0 (was 0 at the pause)".

**I-L4 second review (2026-12-22, fixes only): merge, no High.**
- **Fixed: the progress check measured from the pause.** Rounds during
  the pause may raise the boundary up to the paused learner's position.
  The check now measures from the resume (`l4m_boundary_at_resume`).
- **Fixed: ADR-057 was the stale layer.** Its status and R1 now record
  rev 4: route (a) at request, as `AdminAction`.
- **Owed (Medium): the unit test covers the helper, not the
  supervisor.** These mutants survive:
  - awaiting the handle inside the loop;
  - deleting the `is_none_or(is_finished)` guard.
- **Owed (Low): a round can outlive its supervisor.** The `JoinHandle`
  is not aborted at loop exit. There is no harm today: `retire_shard` has
  no production caller and merges are refused.
- **Owed (Low): a panicking round's `JoinError` is dropped silently.**
- **Owed, older than this change: `ensure_learners` never calls
  `guard_replica_add`.** That function's docstring says every add path
  must.
- **Corrections to my own record:**
  - The round ran *after* the drain (step 5), delaying the next tick's
    drain. It did not run before it.
  - The 3 s stall applies to a blackholed node; a refused port fails
    fast.
  - The supervisor runs on every durable shard, not only namespace
    shards.
- **Checks (2026-12-22).**
  - `@lemma:I-L4` 3 of 3 with the progress check measured from the resume.
  - `I-L4-round-never-advances` re-run against it: killed, "the boundary
    stayed at 0 (was 0 at the resume)". `make` rc=0.
  - A full BDD run on `6e796f18` was cut off by a session restart at
    about 363 of 420 scenarios, so it is **not** a pass. It had two
    failures: the known 7-node drain start flake, and "Multi-shard
    namespace-create elects a raft leader for every shard" (1 of 6 shards
    had no leader within 20 s). The latter passes 5 of 5 alone. A load
    effect of the spawned round is not excluded; the full run is repeated
    with server logs before merge.
- **Full BDD before merge (2026-12-22, `2733f29d`).**
  - CI, `bdd.yml` dispatched on the branch (run 51102570297, release
    build): green, slow-marked unit tests included.
  - Local, debug build: 404 of 420. One root failure and 15 that follow
    from it.
    - Root: "6-node EC read fails when 3 fragments are unrecoverable"
      got the I-CS2 503 instead of `chunk lost`. The scenario needs
      node-1's control-plane confirmation, taken by the listing step, to
      be still fresh at the GET. The log shows node-1 asking for a new
      read index as soon as the peers were gone, so it was not. It passes
      3 of 3 alone. Which step used up the window was not measured. The
      I-L4 change does not touch that read path.
    - The other 15 died in `Given a 6-node kiseki cluster`: the failed
      scenario never restarted the nodes it had killed, and the shared
      cluster stayed broken.
  - The earlier leader-election and drain failures did not recur in
    either run. Their cause is unknown.
  - **Owed (test infrastructure):**
    - restore a shared cluster's killed nodes when a scenario fails;
    - make the `chunk lost` scenario independent of the staleness window.
- **Process: full BDD runs in CI from now on**, by dispatching `bdd.yml`
  on the branch (BDD step 970 s, against about 32 min here; this disk's
  fsync has a 12 ms median). Local runs stay filtered.

**I-V1 WIRED → ENFORCED, plan (2026-12-22).** Lemma `I-V1` (T), unit
`inplace_log_shard_kernel` (`watermark_admits`), same round as I-L4.

- **Mapping (architect default D5, owner may reverse).** Under D27a = (a)
  the `derived` set is the hydrators whose node can answer a read. A
  hydrator behind the boundary is not in it until it has installed a
  shard base. The read path does not test the halt flag; what keeps such
  a node from answering is the read floor (I-V3, I-CS2), which needs the
  store to reach the leader's confirmed index.
- **Lean.** `bridge_I_V1_members`, by induction: a view continues or
  enters at or above the boundary, and the boundary moves only when the
  kernel admits it against every member. It does not assume a node's
  position never goes back. Compiled alone; `verify-lean` is still to run.
- **To do.**
  1. Tag scenarios `@lemma:I-V1`: the paused learner (a view continues)
     and the lost composition store (a view re-enters by the base).
  2. A mutant for the entry half: a base that ends below the retained log
     is installed anyway.
  3. Row, `lemma-obligations`, `make`, `verify-lean`, adversary review.

**I-V1 WIRED → ENFORCED (2026-12-22).**
- **Observed directly.** `/cluster/shards/{id}/leader` now reports
  `hydrator_applied_seq` beside `gc_boundary`. Two `@lemma:I-V1`
  scenarios read both: no member prunes past a paused learner's view, and
  a node that lost its composition store re-enters at or above the
  boundary. 2 of 2 pass.
- **Mutant.** `I-V1.patch` makes the round follow the fastest member.
  Gated run: KILLED, "pruned to 5, past node-4's view at 0". The former
  patch of that name is `I-V1-view-not-reported.patch`.
- **Claim.** The log-shard unit claims `I-V1` for `watermark_admits`.
- **Entry half.** `hkeep` is a hypothesis. The code behind it is the base
  install's guard, held by a unit test, not by a kernel.
- **Counts re-derived:** 162 replay entries (69 bridges), 157 of 221
  claimed, 177 claims across 35 rows. `I-V3`'s claim had returned without
  being recorded.
- **Gate:** 17 ENFORCED, 15 WIRED, 13 UNBUILT.

**I-V1 adversary review (2026-12-22): not earned as first written.**
Pruning was sound; D5 was not.
- **F1 High, two live defects, both reproduced by a red test and fixed.**
  - A conditional write was judged on the receiving node's name index
    with no floor, so a node behind the log let `If-None-Match: *`
    replace an existing object. It now meets the shard leader's read
    barrier first. Mutant `I-V1-conditional-unfloored`: killed.
  - `read()` never compared the object's namespace with the one the
    request named, and the floor confirms the named one's shards. Naming
    another namespace, or an unknown one on the POSIX surface, served the
    object unconfirmed. Such a read is now answered as missing. Mutant
    `I-V1-foreign-namespace-read`: killed. **This was also a hole in
    I-V3 and I-CS2, ENFORCED on `main` since 2026-12-22.**
- **Escalated:** conditional writes racing on different nodes can both
  succeed (`specs/escalations/2026-12-22-conditional-writes-race-across-nodes.md`).
- **F2 Medium.** The model's `b` is `gc_boundary - 1`. Stated in the
  bridge and the row.
- **F3 Medium.** The rebuilt-view step reads after catch-up, so it does not
  see the instant of entry. The row says so, and the base guard has its
  own mutant, `I-V1-base-below-log`: killed.
- **F4.** A removed member can answer from a held confirmation for about
  3 s. Stated in the row.
- **F5.** Stale counts corrected.
- **Second review (2026-12-22): one more hole in D5, fixed.** Each was
  reproduced by a red test first.
  - **High (narrow).** A row survives a restart, its namespace's
    registration need not. Both floors passed an unknown namespace, so the
    object was served unconfirmed. The POSIX floor now looks for it on the
    control plane and the bootstrap shard, as the object floor did, and
    nothing found under a namespace still unknown is answered (read,
    lookup, listing, delete). Test:
    `a_row_whose_namespace_is_not_registered_is_not_served`. Mutant
    `I-V1-unregistered-namespace`.
  - **Medium.** `delete()` met no floor and ignored the namespace it was
    given. It now meets the object floor and answers a foreign object as
    missing. Test: `a_delete_meets_the_floor_and_stays_in_its_namespace`.
    Mutant `I-V1-delete-unfloored`. S3 DELETE maps the refusal to 503.
  - **Medium.** NFSv3 REMOVE turned a refused floor into "no such file".
    It now meets the POSIX floor and answers JUKEBOX (NFSv4: DELAY).
    Test: `an_nfs_remove_on_a_store_behind_the_log_is_not_answered`.
  - Traced and fine by reading: scrub, the `#146` base lookup, the slab
    compactor (it answers no client).
- **Third review (2026-12-22): one regression and one more hole, fixed.**
  - **High, mine.** On a node with no control plane every created bucket
    was unregistered after a restart, so refusing unknown namespaces turned
    working reads into 503. Reproduced on a real server; the same run
    showed writes there already failed with `NoSuchBucket`, an older bug.
    **Decision (architect default, ADR-040 rev 7):** the hydration batch
    records namespaces, and a boot without a control plane restores them.
    D28b (#371) stays open for clusters, where the 2026-12-18 review
    rejected persisting them as a second truth; there a namespace whose
    provisioning failed now answers 503 after a restart. Tests: the
    scenario "A bucket a client created survives a clean server restart"
    and `a_restart_restores_a_namespace_known_only_from_the_log`.
  - **Medium.** `list()` met no floor; S3 LIST could show unnamed rows of
    an unknown namespace. It now refuses as `list_named` does.
  - **Medium.** NFS REMOVE dropped the directory entry by name after the
    delete, so it could drop a file created on the name meanwhile. It now
    drops only the entry of the file it deleted
    (`remove_if_holds_leaves_a_newer_file_on_the_name`).
  - **Low.** A conditional write refuses when the floor confirmed nothing.
- **Fourth review (2026-12-22): ENFORCED earned, with two fixes.**
  - **High.** NFS swallowed a refusal it met after its own floor. When the
    control plane could not be confirmed, GETATTR reported a 64-byte
    object as size 0 (reproduced), LOOKUP said "no such file" and READDIR
    left names out. The LOOKUP and READDIR half was already on `main`, in
    the by-name calls. All three now answer JUKEBOX or DELAY. Test:
    `nfs_passes_on_a_refusal_it_meets_after_its_own_floor`. Mutant
    `I-V1-nfs-swallows-refusal`: killed.
  - **Medium.** A conditional write to an unknown bucket answered 503; it
    answers `NoSuchBucket` again.
  - D5 now says "client data path": `GET /admin/composition/{id}` reads
    this node's store on purpose, as a per-node diagnostic.
- **Fifth pass (2026-12-22), on the NFS change only: ENFORCED earned, no
  High.** Fixed:
  - **Medium.** SETATTR reads attributes, so it met the same refusal and
    answered an I/O error. It now answers JUKEBOX or DELAY.
  - **Medium.** In an NFSv4 COMPOUND the refusal could follow a mutation,
    which a client may then replay. NFS's floor now meets the object floor
    as well, before the first op. Mutant
    `I-V1-nfs-floor-skips-object-floor`: killed. A narrow window stays:
    the confirmation can run out during the COMPOUND while the control
    plane is unreachable.
  - **Low.** PATHCONF leaves out attributes it cannot confirm.
  - **Architect default:** every NFS request that meets the floor now
    needs the control plane confirmed within the namespace's staleness
    bound. FUSE, native reads and conditional writes do not.
  - **Owed (low, older):** NFS reads any other error from `list()` as
    "nothing there", so a storage error can still show size 0; NFSv3
    READ's I/O failure body lacks its `post_op_attr`.
- **Mutants regenerated**, because the code around them changed:
  `I-CS2-object-read-ungated`, `I-CS2-recheck-skipped`,
  `I-V1-conditional-unfloored`, `I-V3-read-ungated`,
  `I-V3-local-binding-served`. All killed.
- **Owed:** seven secondary mutant patches no longer apply on `main`
  either, and no gate notices, since `lemma-obligations` checks only
  `<ID>.patch`: `2d4-one-log-not-per-node`, `D41a-install-drops-registry`,
  `fabric-tcp-role`, `I-C2b-follower-acks-unnoted`,
  `I-N3-floor-kernel-off-by-one`, `I-T1-namespace-owner-write`,
  `I-T1-refusal-indistinguishable`.
- **Closed:** "POSIX floor hardening", owed from I-V3 above.
- **Owed:** NFSv3 RENAME judges existence on the node-local index, and
  CREATE never checks it. A shard base does not carry namespaces.

#### I-L2 stays WIRED; an acked write the leader missed now reaches the log (2026-12-22)

Item 6 of the combined order, reopened.

- **Kernel built and withdrawn.** `intent_removable(applied, incorporated_at)`
  at the self-prune. The adversary review showed it decides nothing: the
  window push follows the delta append under one lock, so a seq in the window
  is already in the log, and Raft's applied index is the same event read
  later. The bridge closed without the comparison. The 2026-12-21 deferral
  suggested this route; it does not work either.
- **What would earn ENFORCED:** a proof that every recorded seq was appended,
  over the apply's own decision (append, duplicate, ancient), and `hstep`
  ("nothing else removes an intent") true of the shipped code.
- **Bug found by the review, reproduced:** an ack needs `min_acks` replicas,
  not the leader. When the leader's hop fails, the rescue fan fills the
  quorum from the followers. The leader drains only its own store, so the
  write waited for an election or a POSIX read. On an S3-only shard it stayed
  unreadable, and once older than the dedup window (60 s or 100,000 entries)
  recovery dropped it as ancient. ADR-047's Finding D foresaw it. It
  preferred a fan that requires the leader, with a steady-state pull as the
  alternative. The shipped fan only tries the leader first. Requiring it
  loses to a stale leader id (I-V3 review, C1), so this is the pull.
- **Fix:** the leader repeats the recovery gather every 5 s
  (`KISEKI_INTENT_PULL_INTERVAL_MS`), as its own task so that a hung voter
  does not hold up the drain. The gather now asks voters concurrently, each
  under a 10 s bound (owed since I-V3: it was serial and unbounded). Ancient
  drops warn once per round, not once per intent.
- **Architect default (owner may reverse):** the 5 s interval. Such a write
  stays unreadable for about that long, plus up to 10 s when a voter hangs
  and plus the drain's own delay under load.
- **Adversary review of the fix: merge after fixes.** Fixed here:
  - The interval counted supervisor ticks. Under load a tick can take
    seconds, so the pull could have come later than the 60 s window. It is
    now a duration.
  - **A second bug, reproduced, older than the pull:** the durable
    composition store checked every bind in a hydration batch against the
    state *before* the batch. An older write later in the same batch took
    the name from a newer acknowledged one, on that node only. The memory
    backend was right, and its test was the only one. A comment claimed the
    next tick would repair it; nothing re-applies a batch. Landing older
    writes late is the pull's normal work, so this had to be fixed with it.
    Reproduced by a single-order test on both backends, red first; mutant
    `I-L2-older-write-wins-in-batch`.
  - The pull test now fails if leadership moved, and checks which write
    landed.
  - The I-V3 scenario "A POSIX read sees a write acknowledged without the
    leader" runs on a cluster with the pull switched off. Otherwise the pull
    could do the barrier's work and hide its mutant.
  - A failed gather is logged; a restore skips what the leader already holds.
- **Re-check of the fixes: merge after fixes.** Fixed here:
  - **A third bug, reproduced, also older than the pull:** a key deleted and
    written again lost its name on any node that hydrated both deltas in one
    batch, because every bind was applied before every unbind. The node
    answered "not found" for an acknowledged object until the key was
    written again. The batch now carries one list of name changes in log
    order (`NameOp`), and an unbind names the composition, not the key.
    Tests: `a_key_deleted_and_rewritten_in_one_poll_keeps_the_new_object`
    (red first), and
    `a_hydration_batch_changes_names_as_its_deltas_would_one_by_one`, which
    runs every sequence of four changes over two objects and two names on
    both backends. It replaces the single-order test named above. The
    reviewer's suggested fix (skip the unbind, and any bind of a deleted
    object) was not used: it can leave an older version bound.
  - The pull restores from whichever voters answered
    (`ShardCommitter::restore_available`). It had used the recovery
    threshold, so with 5 voters and 2 down it did nothing.
  - Third review (the name order and the pull's restore only): merge. It
    added two older problems to the escalation: the "ancient" test can also
    let an applied write through, and a base install leaves stale names in
    the overlay.
  - Mutants, all killed: `I-L2-leader-never-pulls`,
    `I-L2-pull-needs-threshold`, `I-L2-older-write-wins-in-batch`,
    `I-L2-unbinds-applied-last`. `I-V1-namespace-not-recorded` regenerated.
- **Escalated, not fixed** (all older than the pull):
  `specs/escalations/2026-12-22-late-and-stale-intents-vs-deletes-and-failed-writes.md`.
  A delete can be undone by an earlier write that lands after it; a
  returning leader re-applies its own old intents; a failed write can appear
  without its data; and the "ancient" test is a guess, which can also block
  POSIX reads on a shard.
- **Owed:**
  - an intent older than the whole window is still dropped, with an alarm:
    above 20,000 writes/s per shard the 100,000-entry window is shorter than
    the interval, and a leader whose pulls fail for 60 s while it keeps
    applying writes has the same gap;
  - an election or barrier round waits for its slowest voter, up to 10 s,
    although the threshold may be met sooner; a very large backlog on a slow
    link could miss that bound every time;
  - the pull's cost under load is unmeasured: each one carries every voter's
    whole backlog;
  - a voter that lost its disk does not get its pending intents back until
    they are in the log.
- **Gate:** unchanged by this item.

#### I-A7, key lifecycle: design (2026-12-22, item 7 of the combined order)

- **Lemma:** I-A7, still UNBUILT. No Anneal unit or bridge. This is the
  key-lifecycle class, D29c's owed keyserver sink. Today the keyserver writes
  shreds to `tracing` only, and a system-key rotation nowhere.
- **What the spec requires:** `theorem.md` §4 (A) marks the class route (a),
  so its record is owed at once. `Recorded` is stated over the audit log.
- **Architect default (owner may reverse):** the keyserver commits a
  `requested` record to the storage cluster's audit log **before** it
  rotates or shreds, and the outcome after, as retention holds and splits
  already do. If the record cannot commit, the operation is refused.
  - The way in is the existing `ForwardAuditEvent`, admitting the
    `keyserver` role for key-lifecycle event types only.
  - A tenant's shred goes in that tenant's trail; a system-key rotation in
    the system trail.
- **Rejected:** records kept in the key group's own Raft log and pulled
  later. They would commit atomically with the change, but reach the audit
  log late. That is route (c), which the table does not allow for this class.
- **Cost, stated:** a tenant cannot shred while the storage cluster's audit
  group has no quorum. There is no boot cycle: handing out keys needs no
  record, so storage nodes can still start.
- **To build, in order:** admission on the audit side; the keyserver's sink
  and its endpoint setting, required under the production profile; shred and
  break-glass steps; rotation; the I-A7 scenario against a real keyserver.

**Slice 1, built (2026-12-22): the audit side admits a keyserver.** PR #526
merged first (`52af465a`).
- `ForwardAuditEvent` takes a certificate with exactly one keyserver SAN, for
  `KeyRotation` and `KeyDestruction` only, and for no other RPC of the
  service. A certificate naming both roles is refused. The origin is
  `keyserver/<id>`, with its own rate (ADR-025, 2026-12-22 amendment).
- Mutants killed: `I-A7-keyserver-any-event`, `I-A7-keyserver-dual-role`,
  `I-A7-keyserver-guard-every-rpc`.
- Corrected: `audit_forward.rs` said no production node mounts the handler;
  `runtime.rs` does.
- No keyserver sends anything yet, so I-A7 stays UNBUILT. Next is slice 2:
  the keyserver's client and its required endpoint setting.

**Slice 2, built (2026-12-22): the keyserver records its key operations.**
- `crates/kiseki-keymanager/src/key_audit.rs::audited` commits `requested`
  before each rotation, shred and break-glass step, refuses the operation if
  that cannot commit, and records the outcome after. A tenant's objection is
  the exception (review F1, below).
- Production callers: `KeyManagerGrpc::rotate_system_key` and
  `TenantKeyStoreGrpc::destroy` (five RPCs; an objection goes through
  `recorded_after`). A follower refuses first, unrecorded.
- `KISEKI_KEYSERVER_AUDIT_ADDRS` is required under production. Without it, a
  test or dev keyserver logs its records and says so at error level
  (architect default).
- **Found while tracing callers:** two more ways to rotate, both on a
  storage node's own key store, which seals no data, both unrecorded.
  `RotateSystemKey` on the node's `KeyManagerService` and `POST
  /admin/keys/rotate` (with `kiseki-admin keys rotate`) are now refused,
  as `keys shred` was under D26a-iii (architect default; the owner may
  reverse it). #367 stays open: no operator command reaches the keyserver's
  rotation.
- Two older tests expected a production keyserver to exit, and would now
  have passed for the wrong reason (no audit address). They set one, and
  check the message.
- Scenario (`@lemma:I-A7`, `key-management.feature`): a live keyserver's
  shred and rotation appear on all three nodes, each in its trail.
- Mutants killed: `I-A7-key-op-runs-unrecorded`, `I-A7-shred-not-audited`,
  `I-A7-production-keyserver-unaudited`.
- **I-A7 stays UNBUILT.** Of the key-lifecycle class, tenant KEK rotation has
  no production caller, and the post-shred cache wipe and provider
  configuration and migration are not recorded. Other classes still owed:
  maintenance mode, `register_peer`, access request, approval and denial,
  `ReplicationBlocked`.
- **Owed:** the compose files do not set the audit address.

**Adversary review of slices 1–3 (2026-12-22): merge after fixes.** Fixed
here:
- **F1 (High, introduced by slice 2).** A tenant's objection was refused when
  the audit log was down, while its window kept running, so the shred could
  then run over an attempted "no". An objection now takes effect first and is
  recorded after (architect default; `key_audit.rs::recorded_after`). An
  acknowledgement is still recorded first. Mutant
  `I-A7-objection-needs-audit`.
- **F2 (High, introduced).** A client that disconnected or timed out took the
  outcome record with it. The record, the operation and the outcome now run
  in a task of their own, and the operation has a 10 s limit. Mutant
  `I-A7-outcome-dies-with-caller`.
- **F3 (Medium, introduced).** A newly elected leader could file a tenant's
  shred in the system trail. The request is now looked up with a
  linearizable read, and an unknown id is refused unrecorded. The stale
  leader itself is not reproduced in a test. Mutant
  `I-A7-step-on-unknown-request-recorded` covers the refusal on `respond`
  only; approve and execute use the same lookup, untested.
- **F4.** I-K22 no longer says the records are owed (D29c is built).
- **F6–F11.** A definite refusal is recorded as `refused`, not as
  unconfirmed; the span is back on `rotate`; a refusal no longer repeats the
  caller's reason; the objection window starts at the proposal, not before
  its record; the tenant admin's CN is in the record; a follower's refusal
  has a test and a mutant (`I-A7-follower-records-rotation`,
  `I-A7-follower-records-shred`).
- **Second pass, on the fixes.** N1 (Medium): F2's fix let a caller that
  resets its calls queue operations without limit. Each caller now has one
  key operation in progress at a time, held until its outcome is recorded;
  a tenant's admins share one, and an objection has its own (architect
  default). Mutant `I-A7-slot-freed-with-caller`. N2 (Low): an actor longer
  than the audit log accepts is clipped, not refused.

**Owed from the review:**
- F5 (Medium, reduced by N1's fix): records are sent one at a time. A
  tenant now holds at most two places in that queue, but many tenants acting
  at once can still make each other wait past the 15 s limit. Default:
  outcomes ahead of requests.
- `kiseki-control`'s `control_audit.rs::audited` also loses its outcome when
  the caller goes away (F2's shape, there before this change).
- An objection whose record fails is logged, not retried.
- No test for a hung audit address or for a wait on the sender's lock.

**Slice 4, design (2026-12-22): the control plane's unrecorded actions.**

What the code can produce today, read per class of I-A7:

| Class | Live producer without a record | Verdict |
|---|---|---|
| Access requests and answers | `ControlService.RequestAccess`, `ApproveAccess`, `DenyAccess` | build |
| Maintenance mode | `ControlService.SetMaintenanceMode`, `StorageAdminService.SetShardMaintenance` | build |
| Federation peers | `ControlService.RegisterPeer` | build |
| Compliance tags | set only at `CreateOrganization` and `CreateProject` | build, with the tenant's creation |
| Blocked replication | none: no production code replicates to a peer, so nothing is blocked | holds by absence |
| Post-shred cache wipe | none found on a server or client path | holds by absence |
| Provider configuration, migration | none: the provider types have no production caller found | holds by absence |

Architect defaults:
- **Route (a)**, through the helper retention holds already use
  (`control_audit.rs::audited`): `requested` commits first, and the action
  is refused if it cannot. An access answer is recorded in the target
  tenant's trail, and so is the request, since it asks for that tenant's
  data. Peers and maintenance go in the system trail.
- **No objection-style exception.** Denying access leaves the requester
  without it, and an unanswered request grants nothing, so a refused denial
  exposes nothing (contrast review F1 above).
- **`audited` gets F2's fix** at the same time: it still loses the outcome
  when the caller goes away.
- **"Holds by absence" is not WIRED on its own.** Each absent class needs a
  check that fails when a producer appears without a record. Whether such a
  check is enough for the row is put to the adversary review.

Not decided here: what counts as a "policy-enforcement denial" beyond a
blocked replication. I-A7 names the class without listing its members;
analyst item.

**Slice 4, built (2026-12-22): the control plane's actions are recorded.**
- `ControlService`: `RequestAccess`, `ApproveAccess`, `DenyAccess`,
  `RegisterPeer`, `SetMaintenanceMode`, and the creation of an organization,
  project or workload (which sets its compliance tags and quota) go through
  `ControlGrpc::recorded`. `StorageAdminService.SetShardMaintenance` goes
  through that service's own helper.
- An answer to a request that is not the caller's, or is already answered,
  is refused unrecorded: nothing is attempted.
- `control_audit.rs::audited` runs in a task of its own, so its outcome
  survives a caller that goes away (owed from the slice 2 review).
  `storage_admin.rs::audited` still loses it: owed.
- **Found:** `LogService.SetMaintenance` changed any shard's replicated
  read-only state (I-O6), unrecorded, for any storage node's certificate. It
  is recorded now too, through a recorder injected into `LogGrpc`
  (`crates/kiseki-server/src/control_audit.rs::ShardMaintenanceAudit`), and
  refused without one. A first attempt refused the RPC outright. That was
  wrong: `api-contracts.md` specifies it, and it is the only way into that
  state. `SetShardMaintenance` sets a different, node-local flag.
- Scenario (`@lemma:I-A7`, `multi-node-raft.feature`): the access, peer and
  maintenance records on all three nodes, each in its trail.
- Mutants killed: `I-A7-control-action-unrecorded`,
  `I-A7-control-outcome-dies-with-caller`,
  `I-A7-shard-maintenance-unrecorded`, `I-A7-log-maintenance-unrecorded`.
  Seven older `I-A7-hold-*` and `I-A7-ns-*` patches no longer applied after
  the helper changed; they were regenerated and killed again.
- No live scenario calls `LogService.SetMaintenance` successfully
  (`authentication.feature` has one refused). If the recorder were
  not wired in `runtime.rs`, the RPC would refuse, not run unrecorded.
- Local runs of several cluster suites at once made one cluster fail to
  elect a leader; the same set passes alone. Run them one at a time.

**Slice 4, adversary review (2026-12-22): three High, all fixed.**
- **H1, fixed.** Every answer a tenant's admin gave over mTLS was recorded as
  `unauthenticated (no TLS)`: the interceptor named only cluster admins. The
  unit tests injected an identity that production never set, and the scenario
  did not compare actors. Now `tenant <id> admin CN=<cn>`; the scenario
  asserts the actor. Mutant `I-A7-tenant-admin-unnamed`.
- **H2, fixed.** Detaching `audited` left nothing bounding what a caller could
  start and abandon (the keyserver's N1, repeated here). A caller now has one
  action in progress; its next waits in the request, so it goes away with its
  caller, and one caller's actions start in the order sent (M4). The
  gateway, which acts for all its clients, has 16 (architect default). Mutant
  `I-A7-abandoned-actions-pile-up`. Two callers' effects and outcome records
  may still interleave.
- **H3, fixed.** `POST /admin/topology/namespaces/{id}/size-band-pools` and
  `/tier-policy` changed where a tenant's data is placed, unrecorded. They are
  recorded in the tenant's trail (`SetNamespacePolicy`), and so are the HTTP
  routes that create an organization, project or workload. All five are
  refused on a node without an audit log. The two policy routes used to keep
  the change locally when it could not be replicated; now they do not. Mutant
  `I-A7-policy-routes-unrecorded`.
- **M2, M3, fixed.** `RequestAccess` ignored the level and duration asked for
  and stored read-write for 24 h. It stores and records what was asked;
  unstated means read-only, 24 h (architect default). A `tenant_id` that is no
  id, or a scope naming another tenant, is refused. A namespace scope is
  recorded as given: whose it is, is not checked. A denial's reason is
  recorded.
- **M5, fixed.** `SetMaintenanceMode` for one shard switched the whole store.
  Refused.
- **M6, fixed for `LogService.SetMaintenance`**, which is in the shard's
  tenant's trail. `StorageAdminService.SetShardMaintenance` is still
  tenantless, as splits are: owed.
- **L3, fixed.** Without TLS a request's actor is the fixed marker, not the
  name the client wrote.
- **Open, for the analyst (M1).** `GetOrganization`, `ListOrganizations`, the
  HTTP tenant routes and `GET /admin/composition/{id}` let a cluster admin
  read a tenant's setup or an object's metadata with no approval and no
  record. Is that "access to tenant config, logs or data" (I-A7, I-T4)? An
  approval also permits nothing today: `AccessRequest::can_access` has no
  production caller. I-A7 cannot be WIRED before this is settled.
- **Owed (Low):** hold ids, namespace names and failure reasons are recorded
  unquoted; an over-long field is refused as retryable; a definite refusal is
  recorded as "outcome unconfirmed"; a panicking effect leaves no outcome; a
  foreign access request id answers PERMISSION_DENIED, an unknown one
  NOT_FOUND. gRPC creates an organization with `CrossTenant` dedup and HTTP
  with `TenantIsolated` (ADR-044); nothing reads the field.
- **Correction** to the design table above: `InternalProvider` does have a
  production caller (`tenant_keys.rs`). Provider *configuration* still has
  none.
- One `make` run failed in `multiplexed_audit_group`
  (`an_audit_record_reaches_every_member_over_the_shared_listener`, member 2
  never got the record). It passed 6 of 6 alone. Cause not established; the
  test drops its listener's bind error, so a port taken by another test would
  look like this.

**Slice 4, second pass, on the fixes (2026-12-22).** H2's fix had two new
defects:
- **N1 (High), fixed.** A gateway's first touch runs in a task of its own on
  the Raft runtime, so one whose client had left kept its turn in the queue
  for the gateway's 16 places, and delayed every other client's. It now ends
  with its client (`AbortOnDrop`). Mutant
  `I-A7-abandoned-first-touch-queues`.
- **N2 (Medium-High), fixed.** A Raft write waits for a quorum without a
  limit, and kept its caller's place meanwhile, so one stuck shard blocked
  everything else that caller did on the node. An effect now has 20 s, after
  which it is recorded and answered as unconfirmed; an action waits at most
  10 s for its caller's earlier one, then is refused unrecorded (architect
  defaults). Mutant `I-A7-stuck-effect-keeps-its-place`.
- **N4, N6, N7, N8, fixed:** `docs/api/grpc.md` claimed `CreateNamespace` is
  recorded; an error sent admins to an RPC that refuses them; "not kept
  locally" had no test (mutant `I-A7-unreplicated-policy-kept`); a clipped
  name is now marked as clipped.
- **N3, owed.** Two placement-policy changes in quick succession can still
  lose the first: the hydrator overwrites this node's record as it catches
  up, and the second change starts from that. Older than this slice; the
  comment that called it solved is corrected.
- **N5, owed.** The admin namespace route checks for a duplicate, and both
  proposers check leadership, before the wait. A retried create can answer
  201 with shard ids that do not exist, and a node that loses leadership
  while waiting records a request it then fails. Belongs with the owed "the
  state machine must say whether it created the namespace".
- **Stated:** a first touch refused a place falls back to a local
  single-shard namespace, unrecorded, as it does in any other failure of the
  proposal (gap (1) in the I-A7 row).

**#527's full scenario run (51159987565), commit `8320d0cd`.** Attempt 1
failed only on "Throughput scales with shard count" (1.3x, needs 1.5x; the
same on `main`, run 51025934698). Attempt 2 failed only on "Operator
workflow — graceful node retirement" (`drive_voter_replacements`:
`raft unavailable`). Both run an in-process `RaftTestCluster` from crates
#527 does not change. **Owed (test infrastructure):**
`test_cluster.rs::add_learner` and `change_membership` drop openraft's error,
so a leader change between finding the leader and calling it cannot be told
from a lost quorum, and is not retried.

**Ruling on M1: what "tenant config" is (analyst default, 2026-12-22; the
owner may reverse it).** Under I-T4 and I-A7:
- **Not tenant config:** an organization's own record (name, compliance tags,
  quota, dedup policy). The cluster admin creates it and sets those
  (`api-contracts.md`, Control Plane table), so reading them back crosses no
  boundary. `GetOrganization`, `ListOrganizations` and their HTTP
  counterparts stay open and unrecorded.
- **Tenant config or data:** what is made inside the organization. That is its
  projects, workloads and namespaces, and an object's record
  (`GET /admin/composition/{id}`: namespace, size, chunk ids).
- A cluster admin reads all of these today with no approval and no record:
  the HTTP routes `/admin/tenants/projects`, `/workloads`, `/namespaces`,
  `/describe` (for those kinds) and `/admin/composition/{id}`.
- **Next slice (5):** design first. An approved, unexpired access request must
  permit the read (`AccessRequest::can_access`), and each read is recorded in
  the tenant's trail before it is answered. To settle there: access requests
  live in one node's memory, so an approval is unknown to the other nodes and
  lost on restart; the HTTP routes share one credential, so they cannot say
  which admin asks; the audit query's opt-in (I-A2) is the precedent for a
  development escape.

### The throughput scenario's measurement (2026-12-22)

"Throughput scales with shard count" failed four full runs in one day (one on
`main`). It compared one round of 20 sequential writes with one of 100
concurrent ones, some 15 ms each on a CI runner. Undisturbed the ratio is 7 to
8, on disk and in RAM, debug and release. Under CPU contention single rounds
ranged from 1.7 to 14.9. The bar (1.5) is unchanged; the scenario now takes the
median of five alternating rounds, and a failed concurrent write fails it
instead of counting as throughput. 12 of 12 runs pass, 6 of them under load; with the writes serialised, 6 of 6 fail.
**Owed:** the scenario says 10 shards, but the step drives one Raft group from
10 writers. It shows that one shard batches concurrent writes, not that
throughput scales with shards (ADR-026).

### I-A7 slice 5, design: a cluster admin reads tenant data only with the tenant's approval (2026-12-22)

**Lemma.** I-A7's `adminAccess` class ("cluster-admin access to tenant
config, logs or data, with the tenant-admin approval that permits it").
It also gives I-T4 its first production caller of
`tenant_policy_kernel::access_grant_is_active`. No Lean change is planned:
the kernel exists and is proven, and nothing calls it.

**Today.** `POST`-side access requests exist (slice 4), but an approval
permits nothing. It lives in one node's memory, so the other nodes do not know
it and a restart loses it. The reads it should permit are open.

**Decisions (architect defaults; the owner may reverse any).**
1. **Requests and answers are replicated**, as retention holds are (D28e): two
   control-plane commands, `RecordAccessRequest` and `AnswerAccessRequest`.
   The first answer stands: apply ignores a second, and says so in its
   response, so the audit record of a lost race reads "failed". The proposer
   stamps the time; apply reads no clock (ADR-049). An entry is dropped once
   its window has closed, or after 30 days unanswered.
2. **A read names the request it relies on:** `?access_request=<id>`. The HTTP
   admin routes share one token, so they cannot tell which admin asks. The
   approved request names the admin and the tenant.
3. **The check** is the kernel's: approved, same tenant, inside the window. A
   namespace-scoped approval reaches that namespace only. A node decides from
   its own replica: one that lags refuses more, never less, because nothing
   revokes an approval (a revoke is not specified).
4. **The record** goes in the tenant's trail before the answer is sent, route
   (a). It names the request, its requester and what was read. If it cannot be
   committed, the read is refused.
5. **Routes.**
   - `/admin/tenants/projects`, `/workloads`, `/namespaces`: only the
     approving tenant's rows.
   - `/describe` for those kinds, and `/admin/composition/{id}`: only if the
     object is that tenant's. Another tenant's object is answered as a missing
     one (I-T1's existence rule).
   - Without an approval: 403, naming `RequestAccess`. Organizations stay open
     (the M1 ruling above).
6. **Development escape:** the I-A2 opt-in
   (`KISEKI_AUDIT_CROSS_TENANT_READ`), which already records itself as a
   security downgrade, also permits these reads without an approval. They are
   still recorded. The test harness reads `/admin/composition/{id}` in many
   scenarios and takes this path.

**Trust, stated.** A follower forwards the command to the control-plane leader
over the fabric (`SubmitControlCommand`), which cannot re-check the tenant's
certificate. A storage node could therefore forge an approval, as it can a
retention hold (review F1, 2026-12-21).

**Order of work.** (a) Commands, state and registry, with the kernel check;
(b) the five routes and their records; (c) a live scenario: refused without an
approval, served on a node other than the one that took the answer, refused
for another tenant, recorded on every replica; (d) mutants for the check, the
record and the tenant filter; (e) adversary review.

**What is then left for I-A7 WIRED:** a check that fails when a class held by
absence gains a producer (blocked replication, post-shred cache wipe, provider
configuration), and the analyst ruling on "policy-enforcement denial".

**Built (2026-12-23), before review.** As designed, with these differences:
- **Six routes, not five:** the dashboard's tenants fragment listed every
  tenant's projects and workloads. It is polled and names no approval, so it now
  shows organizations only.
- **The scenarios use a test knob, not the opt-in.** On a plaintext cluster no
  caller has a tenant identity, so nobody can approve. The default cluster must
  also keep refusing (I-A3), so it cannot be opted in.
  `GET /admin/test/composition/{id}` serves the harness, and **a production node
  now refuses to start with `KISEKI_ENABLE_TEST_KNOBS=1`**.
- **A named request decides, opted in or not.**
- **Acknowledged by a majority**, not by every voter as a hold is: a node that
  lags an approval refuses.
- **Clock skew:** an approval more than 60 s in a node's future is refused there.
  Within that, skew moves the window by as much.
- Analyst ruling: which shards a namespace has, and where, is topology, which
  the cluster admin operates. `/admin/topology/shards` and `/cluster/info` stay
  open.

**Checks:** 906 tests in `kiseki-control`, `kiseki-server` and `kiseki-client`;
12 mutants killed, one of them only by the live cluster; live, one at a time:
`lemma:I-A7` 5/5, I-A3 1/1, I-A2 1/1, "etention hold" 4/4, "placement" 6/6.

**Adversary review (2026-12-23), nine findings; 1 to 8 fixed.**
1. **High.** The two commands sat above `SetClusterProfile`. The Raft log is
   postcard, which encodes a variant by its position, so a cluster's recorded
   profile would have been misread on replay. They are last now, and a test pins
   every position.
2. The window ran by the clock of whichever node took the answer. The leader
   stamps it now, and refuses a forward whose clock is more than a minute off.
   Left: a leader whose own clock is wrong shifts the windows it stamps.
3. A lost reply left an approval in force with its outcome unconfirmed. Giving
   the same answer again now succeeds and is recorded; the window does not
   restart.
4. The size-band route answered with the bands it had not changed, and took an
   empty body, so it read a namespace's policy. It does neither now.
5. `no_fanout=true` skipped the record of an opted-in audit read. It is recorded
   whatever the flags.
6. The snapshot test built no snapshot, and nothing restarted a node. Both are
   covered; the scenario restarts node-3.
7. Lists were looked up before the approval was judged.
8. A window is at most 720 hours, a requester has at most 100 requests waiting,
   and a node commits one read record at a time.

**Exception to state with the claim:** `/admin/topology/shards` maps namespace
ids to shards, and gRPC `ListShards` maps shards to tenants. A cluster admin who
joins them learns which namespace ids a tenant has. That is topology, by the
ruling above.

**Checks after the fixes:** `kiseki-control` and `kiseki-server` tests; 19
mutants killed in all; live, one at a time: `lemma:I-A7` 5/5 (with the
restart), I-A3 1/1, I-A2 1/1, "etention hold" 4/4. The fixes had no second
review.

**Owed:** the audit-trail read (`/admin/audit/query?tenant=`) takes the opt-in
only, not an approval; there is no revoke; `GET /admin/chunk/{id}` is open and
unrecorded, and tells anyone who holds a chunk id its size, refcount and creation
time (finding 9, predates this slice).

### I-A7 step 6: the classes nothing produces, and "policy-enforcement denial" (2026-12-23, open)

**Read, not yet built.** Slice 5 is PR #529.

**Proposed analyst ruling, for the adversary review.** A policy-enforcement
denial is a refusal of a request that is authenticated, authorized and well
formed, made because of a policy an administrator set: a quota, a compliance
tag, a retention hold, a residency rule, a namespace's flag. A failed identity
or authorization check is not one: it is an authentication event, and on the
native path `I-NG7`'s security-failure event. `BridgeNativeGatewaySemantics.lean`
puts every boundary refusal in the `policy` class, which is wider than this
(the review below: the definition has to say so).

**What refuses by policy today:**

| Policy | Where | State |
|---|---|---|
| Quota ceiling, at creation of a project or workload | `tenant.rs` `validate_quota`, inside the audited effect | recorded as the outcome |
| Quota, on a write | `check_quota_consumption` | no caller |
| Compliance tag against a shred | `check_shred_allowed` | no caller |
| Data residency | `FederationError::DataResidencyViolation` | never constructed |
| Trusted-compute flag (native) | ticket fields only | no check exists |
| Advisory policy violation | `AdvisoryAuditEvent::PolicyViolation` | `I-WA8`'s class |
| Retention hold against chunk GC | `ChunkError::RetentionHoldActive` | an internal GC step, not a request |

**Key-lifecycle classes with no producer:** `MemGateway::wipe_decrypt_cache`,
`TenantKeyGroup::rotate_kek` and `run_rotation_monitor` have no production
caller; no provider configuration or migration path was found.
`TenantKeyCache` drops a key when its TTL ends or when the keyserver answers
that the tenant is shredded. Proposed: that is expiry, not the wipe of ADR-057
R4, because the entry is past its TTL either way and the shred is recorded.

**Built:** `verification/absent-producers.py`, in `make` and in the CI job that
checks the lemma index. It names each absent producer and fails when one gains a
production caller, or when its own definition is gone. Its self-test plants a
producer per entry. It is a regex search: a producer written from scratch under
a new name is not seen.

**It found one on its first run.** `SetMaintenanceMode` makes the control
plane's namespace registry read-only, and the registry then refuses new
namespaces. That is a policy-enforcement denial by the ruling above, and neither
`ControlService.CreateNamespace` nor `POST /admin/tenants/namespaces` recorded
it, nor a creation. Both record now, route (a): test
`a_namespace_refused_in_maintenance_is_recorded` and
`a_namespace_creation_or_refusal_is_recorded`; mutants
`I-A7-namespace-registry-unrecorded`, `I-A7-namespace-route-unrecorded`.

**Checked since:** the HTTP creation routes judge the quota inside the audited
effect (`admin_change_audited`), so a refusal is recorded. The keyserver never
looks at a retention hold before a shred, so no such refusal exists to record;
the missing check is `I-K22`'s and ADR-010 §3's, not this row's.

**The write path:** a composition's namespace has a read-only flag that refuses
writes, and nothing in production sets it; the gate pins that. Merges are
refused by a constant, which the gate pins too.

**Adversary review of the row (2026-12-23): not WIRED.** What must change first,
in the order it will be built:
1. **First touch (High).** `ensure_namespace_exists` in `mem_gateway.rs` falls
   back to a local, unrecorded namespace when the provisioner fails: on every
   node that does not lead the control plane, and on the leader during an audit
   outage. Architect default: no fallback when a provisioner is wired. A
   follower's first touch goes to the leader, and a failure is a retryable
   refusal. Single-node mode records it too.
2. **`GET /admin/chunk/{id}` (High)** is an admin read of tenant data with no
   approval and no record.
3. **The meaning of "policy-enforcement denial" (High)** belongs in
   `theorem.md` and `invariants.md`, not only here. It has to agree with the
   bridge, name where authorization refusals and boot configuration go, and
   treat a shard's maintenance state and the registry's read-only state alike.
   Today the first refuses writes unrecorded and the second is recorded.
4. **The gate misses** other spellings: the `read_only` shorthand, a value
   passed on, the bare error path, a provider constructor not called `new`. It
   also has no entry for `execute_split`, `SetPlacementPolicy`,
   `SetWorkloadParams` and `RetireShard`.
5. **The row's evidence:** an enforcement point, a caller, `I-A7.patch`, the
   classes that are vacuous, and the records that carry no tenant (splits,
   `SetShardMaintenance`, namespace-scoped holds): fixed, or stated.

To state in the row: `SetClusterProfile` is committed at boot unrecorded; the
loser of a `CreateNamespace` race records `applied`; native denial records are
best effort.

**Blocker 1, design (2026-12-23, architect default; the owner may reverse).**
- **The leader is asked, not bypassed.** `ControlPlaneProvisioner::provision`
  submits through `ControlRaftRegistry::submit`, as holds and access answers
  do: on a follower it forwards `CreateNamespace` over `SubmitControlCommand`.
  `forwardable` admits it from one other voter's fabric certificate (D41). A
  storage node can already forward a split or a hold, so this adds no new kind
  of trust.
- **The node that took the request records it**, route (a), in the owning
  tenant's trail, as an honest forward does today. `SubmitControlCommand`
  itself still records nothing.
- **No fallback when a provisioner is wired.** `ensure_namespace_exists`
  returns a retryable refusal (S3 503, NFS DELAY) if the record or the command
  cannot commit. This trades availability for the record: a first touch during
  a control-plane or audit outage fails. Writes to a namespace that exists are
  not touched.
- **The state machine says whether it created the namespace.** A duplicate
  answers `NamespaceExists`, so the loser of a race records that and not
  `applied`. If the namespace belongs to another tenant the answer is a
  refusal.
- **Single-node mode** has no control plane and no provisioner. Its local
  creation is recorded through the same helper before the store changes.
- **Tests first:** a follower's first touch is recorded and creates one
  namespace in the shard map; a refused record creates nothing, locally or in
  the map; a race's loser does not record `applied`; one live scenario writes
  through a follower.

**Blocker 1, built (2026-12-23).** As designed, in
`crates/kiseki-server/src/first_touch.rs`: `ControlPlaneNamespaces` with a
control plane, `LocalNamespaces` without one. What building it settled:
- **A forwarded `CreateNamespace` may only be a first touch**
  (`first_touch_shape`): one new shard over the whole key range, on voters,
  with no policy. Otherwise a storage node could choose a tenant's layout or
  policy, or put a used shard into a second map. The leader checks before it
  proposes; two forwards racing on one shard id are not caught in apply.
- **A majority confirms it**, not every voter. The old path waited for every
  voter, so one dead node stopped every first touch.
- **A loser's shards get no Raft group:** `NamespaceExists` skips the apply
  hook.
- **Another tenant's name** is refused: S3 409 `BucketAlreadyExists`.
- **The admin route** now answers 409 to the loser of a race, where it said
  201 with shard ids that did not exist (N5's second half). No test covers
  that race on the route itself.
- **`NamespaceCreate` delta:** if it cannot commit but the control plane holds
  the namespace, the first touch succeeds. The control plane registers it on
  every node.

This also removes the fallback that could stall a follower for good
(`specs/escalations/2026-12-15-hydrator-exhausted-retries-advances-past-an-acked-write.md`,
"created on the fallback path").

Checks: 592 unit tests of `kiseki-server` and the gateway's namespace code;
live `lemma:I-A7` 5/5, the first touch now through a follower. Mutants killed:
`I-A7-ns-first-touch-fallback`, `-unrecorded`, `-unwired` (live),
`I-A7-ns-local-first-touch-unrecorded`, `I-A7-ns-loser-recorded-applied`,
`I-A7-ns-forward-any-shape`, and again `I-A7-ns-admin-unrecorded` and
`I-A7-approval-node-local` (both live), whose anchors had moved.

**Blocker 2, built (2026-12-23, architect default).** `GET /admin/chunk/{id}`
is gone. Only the test harness used it, it read the bootstrap tenant's rows
whoever's chunk it was, and a chunk id does not name the tenant whose approval
would be needed. The harness reads `GET /admin/test/chunk/{id}`, behind the
test knobs that production refuses to start with. An operator who needs it
gets it back with a tenant and an access request. Mutant killed:
`I-A7-chunk-read-open`.

Checks for both: `make` rc=0 (3,209 + 132 tests, 254 smoke scenarios), then
live `lemma:I-A7` 5/5 and `chunk-storage.feature` 25/25. Not yet run: the full
scenario suite, and a second adversary review.

**Blocker 3, written (2026-12-23, analyst default; G44).** The definition is in
`theorem.md` §4 (A), and the `I-A7` row points to it. It differs from the
ruling proposed above in one way: it says what is *not* a denial. A write
refused in maintenance mode is an operational state (`I-O6`), so neither a
shard's maintenance refusal nor the registry's owes a record. The registry's is
recorded all the same, because a creation is. `SetClusterProfile` is start-up
configuration (`I-O10`). The bridge's `policy` class is wider than the
definition, and its comment says so.

The native `workflow_ref` refusal is a denial. It is recorded, as an
`AuthFailure`; if that append fails, the write is still refused and the failure
is only logged. The row has to say that.

**Blocker 4, built (2026-12-23).** `absent-producers.py` covers 14 classes, up
from 10: also `execute_split` and proposals of `SetPlacementPolicy`,
`SetWorkloadParams` and `RetireShard`. It now lists the spellings of
`read_only` that cannot turn it on and reports every other, catches the bare
error path, and any associated function of an external KMS provider. Self-test
56/56, several spellings planted per class.

Checks for blockers 3 and 4: `make verify-lean` rc=0 (25/25 units, 162
declarations replayed) and `make` rc=0.

**Blocker 5, built (2026-12-23).** Three records carried no tenant, so they
were missing from that tenant's export (`A_export`). Splits and
`SetShardMaintenance` now take the tenant from the shard; a hold takes it from
`RetentionHoldRegistry::hold_tenant`, which looks the namespace up in the
control plane's map. A hold's scope is free text and any hold stops all
reclaim, so a name the map does not hold still goes to the system trail; the
bootstrap namespace is one. A split of a shard that does not exist is now
refused before it is recorded: nothing was asked of any tenant.

Mutants killed: `I-A7` (the row's: no `requested` record; 3 of 5 live scenarios
fail), `I-A7-split-not-in-owners-trail`,
`I-A7-chunk-maintenance-not-in-owners-trail`, `I-A7-hold-owner-unresolved`,
`I-A7-hold-tenant-dropped`; five older ones regenerated and killed again. Live
`lemma:I-A7` 5/5 on the unmutated build.

**Second adversary review of the row (2026-12-23): NOT WIRED.** The row was
drafted as WIRED and went back to UNBUILT. Each blocker was checked in the code and
stands:

1. `SubmitControlCommand` commits a policy or topology change with no record.
   The draft row excused it with "Ax-H: such a node is trusted". That was
   wrong twice: Ax-H is the time axiom, and the owner's D41 puts a node
   credential acting outside its forwarding role inside A-E4 for (A). D41 step
   4, the leader's relay record, was owed and is now a blocker.
2. A hold names a namespace in free text. A bucket name ("trials") did not
   resolve to its owner, although the id is derived from it (UUIDv5), nor did a
   namespace made through `ControlService`, nor the bootstrap namespace.
3. The `workflow_ref` denial has no producer: only tests call
   `with_workflow_ref_required`. The draft row called it live, and the gate
   does not watch it.
4. The new mutant patches were untracked.

Fixed with them: a hold id used again for a different scope answers "applied"
and changes nothing (a false record); a first touch checks the shard map's
tenant when the namespace is there but not in the local store; the reason G44
gives for a maintenance refusal ("retriable") does not match the code; the row
must name organization reads, drain voter replacement and the empty snapshot
routes.

**Built the same day.**

- **Relay record (D41 step 4):** `StorageAdminGrpc::record_relay` commits one
  record before the leader proposes a forwarded command, in the trail of the
  tenant the command is about. For what exists already the tenant is looked up
  on the leader (a split's from its shard, a release's from the hold); a new
  namespace and an access request name their own. The actor is the forwarding
  node's certificate. It says "relayed: ...: requested" and claims no outcome. What cannot be recorded is not proposed
  (`UNAVAILABLE`, which forwarders already retry). One record, not two: the node
  that took the request records the outcome.
- **A hold's owner:** `ControlStateMachine::namespace_tenant` looks a name up as
  an id, then as a bucket name, then as the bootstrap namespace;
  `ControlService` then tries its own namespaces.
- **A hold id used again** for a different hold answers `ALREADY_EXISTS`; the
  same hold sent again still succeeds.
- **`workflow_ref`:** in the producer gate (15 classes, self-test 59/59) and in
  the row's vacuous list.
- **The shard map's tenant** is checked on a first touch, also before the local
  store has the namespace.
- **Placement of a first touch:** on the control-plane leader, off draining
  nodes. It was always the first configured peer. The missing fallback made
  that visible, so it was fixed here.

Eight new mutants killed: `I-A7-relay-unrecorded`,
`-relay-trusts-named-namespace`, `-hold-bucket-name-unresolved`,
`-hold-bootstrap-unresolved`, `-hold-id-reused`,
`-hold-registry-namespace-unresolved`, `-ns-placed-on-first-peer`,
`-ns-mapped-owner-unchecked`; three regenerated and killed again. Live
`lemma:I-A7` 5/5; the mTLS hold scenario now reads the owning tenant's trail and
requires the relay records.

**Third reading (2026-12-23): one more path.** The reviewer confirmed the
fixes above and found that a node certificate could append a `NamespaceCreate`
delta through `LogService.AppendDelta` or `AppendChunkAndDelta`. Every hydrator
applies it as an overwrite, so it could change a namespace's owner,
`read_only` flag and tier policy with no record. A write intent from a peer was
a third way in, through the same decoder. No forwarding path sends the operation
(`emit_namespace_create` appends locally), so the decoder now refuses it. Mutant
`I-A7-remote-namespace-create`: killed. The relay record also refuses, under the
production profile, when no audit log is wired. The reviewer accepts both
rulings below, and that the relay record names no claimed admin (ADR-025
amended).

**Rulings (analyst default).** Raft membership is not the shard map (D6), so a
drain's voter replacement is not a topology event; the drain is recorded. The
maintenance refusal stays outside G44: `I-O6` itself calls it retriable, so the
spec is right and the code is not.

**Owed from this review (none breaks the lemma):**

- `kiseki-log`'s gRPC maps `MaintenanceMode` to `FAILED_PRECONDITION`, while
  `I-O6` asks for a retriable error.
- `CreateBucket` answers success for a namespace that is in the map but has no
  shard leader; only the creating call waits.
- `POST /admin/topology/namespaces` keeps its id as given. An uppercase UUID is
  another namespace than the one a first touch names, and a raw name such as
  "trials" shadows the bucket of that name when a hold's owner is looked up.
- A first touch falls back to the configured order when the control-plane leader
  is itself draining, and the first node in it may be down.
- A node can put a misleading relay record in another tenant's trail by
  forwarding a creation of a namespace that exists; nothing changes.
- `topology_change_audited(None, ..)` runs the change; `admin_change_audited`
  refuses.
- `ops_maintenance` answers "enabled" and changes nothing.
- `SetShardMaintenance` falls back to the system trail when the shard's health
  cannot be read.
- `first_touch_shape` accepts no members, a leader outside the members and an id
  that is not a UUID.
- Two first touches at once on a node without a control plane both record
  "applied".
- 27 mutant patches no longer apply, and no gate notices (`lemma-obligations`
  checks only `<ID>.patch`).

### A shard base left out rows its donor wrote itself (2026-12-23)

**Found** by the adversary review of the I-L7 design, by reading; **reproduced**
in `a_row_written_before_its_own_create_delta_is_in_the_shard_base` (the base
came out empty) before the fix. Lemma: `I-L4`, its last conjunct (the boundary
advances only while the shard base is obtainable), and ADR-040 §D6.2.

- An NFS create and a multipart complete write the composition row before the
  Create delta is hydrated on that node. `stage_create` found the row present
  and staged nothing, so the row never got an owner, and `export_shard_base`
  reads owned rows only. After pruning, a node that recovered from that donor
  did not have the object, and nothing reported it.
- **Fix:** `HydrationBatch::owned`; both backends attribute those rows in the
  batch that applies the delta.
- The live scenario for §D6.2 wrote plain S3 objects only, whose rows the
  hydrator writes itself on every node, so it could not see this. It now also completes a
  multipart upload through each node.
- Mutant: `I-L4-base-drops-local-rows`.

**Owed.** A row a node wrote itself whose delta it has *not* hydrated has no
owner when that node installs a base. If the object was deleted at or below the
base, the row stays as a ghost on that node. Default: at install, drop the
unowned rows whose shard is the base's and that the base does not carry; needs
the log shard at write time, which the gateway knows.

### I-L7: sealed names in the composition store — design (2026-12-23)

**Selected** as the next UNBUILT row: D26e is decided (2026-12-18: look names up
by a keyed hash, seal names and values, key derived from the tenant root and not
from an epoch) and the failing scenario exists (`key-management.feature`, "No
object name reaches a device unsealed", `@deferred-feature`). Role: architect.
Lemma: `I_L7`, no tenant payload on a device except under a seal by that
tenant's key. Unit and bridge: none (WIRED is the target).

**Reviewed** by an adversary before building: GO WITH CHANGES, 7 High (one of
them the shard base defect above, fixed separately). This is rev 2, with the
changes in.

**Read in the code, 2026-12-23**
- The names are in three fjall keyspaces of the composition store: `names` and
  `name_seqs` (key `ns || name`) and `names_rev` (value `ns || name`).
- `content_type` is in the `comps` record. No delta carries it: it is set on the
  ingress node only, followers never have it and a rebuild loses it. (Rev 1 said
  it came in the sealed payload; that was wrong.)
- A listing by prefix already walks the whole namespace and filters
  (`name_list`). (Rev 1 said it is a range scan; that was wrong.)
- The storage trait is synchronous and has users with no tenant key: shard base
  export and install, reclaim, the compactor, boot.
- `DeltaHeader.hashed_key` is a hash of the namespace and the random composition
  id, not of the name as its comment says. No leak.
- The review found no other file under the data directory holding a name, an
  attribute or inline data, on the paths it read. It did not read the chunk
  metadata, small-object store, NFS state and backups beyond their comments.

**Design**
1. *Storage holds no key and no name.* `CompositionStorage` takes a 32-byte
   `NameToken` where it took a name, and an opaque `SealedName` beside it. The
   keyspaces become `names`: `ns || token` → `comp || sealed name`; `name_seqs`:
   `ns || token`; `names_rev`: `comp` → `ns || token`. One typed decoder reads
   the `names` value at every site; today several treat it as a bare id.
2. *The caller brings the key.* `kiseki-composition` stays crypto-free: it
   defines `NameKey` (`token`, `seal`, `open`, `check`) and an async
   `NameKeys::for_tenant`. Each `CompositionStore` method that takes or returns
   a name takes a `&dyn NameKey`. One key serves the whole operation, and token
   and seal are computed before any lock. Nothing stores a `NameKey`. The
   tenant is the registered namespace's owner, never a handler's fallback, and
   ownership is checked before the key is fetched.
3. *Keys.* HKDF-SHA256 from the tenant root, with distinct labels, per tenant:
   a token key (HMAC-SHA256 over the 16-byte namespace id, then the name, not
   truncated) and a seal key. Each name is sealed under `HKDF(seal key, token)`
   with a fixed nonce and the token as associated data. (Built so 2026-12-23: a
   key per namespace gave the same separation and needed a cache of its own.) A token determines its name, so a
   key only ever seals one plaintext, and replicas are byte-identical. (A random
   nonce under one key would pass 2^32 seals in a busy namespace within a day.)
   Derived keys live in the `TenantKeyCache` entry: locked memory, same
   admission (I-O3) and same expiry (I-K15).
4. *A changed root is refused, not read as empty.* The store keeps a check value
   per namespace, derived from the root under its own label, written with the
   first name.
   An operation whose key does not match it fails. Under a new root (ADR-003,
   recovery) the names can be made again only from readable deltas; that
   procedure is not built, and neither is root replacement.
5. *Content type.* Sealed under a tenant-wide key derived per composition, with
   tenant and composition id as associated data, because a rename can change the
   namespace. It can be set again for the same composition, so it uses a random
   nonce. It is sealed before the object is written, and opened only for a
   caller that returns it.
6. *No key.* The operation fails as `ServiceUnavailable`, or as shredded with
   its own type, before it changes anything: multipart complete before finalize,
   a write before its chunks, an NFS rename before `dir_index`. NFS must not
   turn either into "no such file" or into success, as it does today with any
   store error. Reads by composition id and reclaim work without a key.
7. *Hydrator.* It fetches the name key with the payload key, before staging. A
   missing one is a transient skip, never an applied row without its name.
8. *Memory.* The pending overlay is keyed by token and holds sealed names. The
   NFS `DirectoryIndex` keeps plaintext names for the life of the process, so
   it answers only while the tenant's key is live and is wiped on expiry.
9. *Shard base.* It carries tokens and sealed names as stored, so a receiver
   needs no key and no name crosses the wire in clear. The messages get a
   version, and a mismatch is refused: postcard would read an old donor's
   plaintext name as a sealed one.
10. *Layout stamp 3 and record version 2, together.* An older store is refused
    at open and boot fails. The operator wipes it; the node then replays the
    log, or pulls bases if it was pruned. A pruned shard with no upgraded donor
    is lost. Acceptable only because there is no installation.
11. *The log refuses what is not sealed.* `LogService` wraps the raw log store
    and stores what it is sent. It checks `parse_sealed_delta` and refuses, or
    the lemma cannot be claimed.

**Listing** opens every name in the namespace. It is already linear, so no
directory-structured token (which would also show shared parents). To be measured
at 10^5 names before merge.

**Spec gap to close first (analyst, G45): equality of names.** A token shows
whoever reads the device that a name in a namespace is used again. That is not
structure under G38: "delete `a`, create `a`" and "delete `a`, create `b`" have
the same structure and different tokens. **Default:** a new item D12 (d), "which
names within one namespace of `t` are equal". Name references get their own
kind and MAC domain; `EquivT` and `IdsOk` change with it, and `N_iso` and
`N_shred` are proved again. G45 also states that a namespace id is an unkeyed
hash of the bucket name, so a bucket name can be confirmed by guessing.

**Slices:** (1) G45 and Lean; (2) key derivation, check value and codec;
(3) storage layout, store API, hydrator, overlay, shard base and `content_type`
under one stamp; (4) typed key failures through the gateway, NFS and the
directory index; (5) `LogService` refuses unsealed payloads; (6) the scenario,
widened to a follower, a POSIX create, a multipart upload, a rename, a restart,
key loss and a pulled base, its mutants and the row.

**Owed from the review, not blocking:** names in `warn` log lines; one tenant's
missing key stalls every tenant on a shared shard; `rebuild_blocking` logs a
shard stopped on a missing key as rebuilt; `bind_name` and `unbind_name` do not
take the name locks; the client-chosen `idempotency_key` is stored in clear.

**Slice 1 built (2026-12-23): G45.** D12 item (d) is in `theorem.md`. In Lean:
`RefKind.name ns`, one MAC domain per kind, `EquivT.eqn`, `MacOk`, and `I_L7`
over names as well as payloads. The reference execution stores two sealed names
with their tokens. `names_item_is_needed` settles the choice between "structure"
and "declared": without the item (N) is false. (N) and `kiseki_safety` are
proved again on `propext` and `Quot.sound`. No lemma verdict changes.

**Slice 2 built (2026-12-23): keys.** `kiseki_crypto::NameKeys` derives the
token, seal and attribute keys and the check value from the tenant root.
`kiseki_composition::naming` holds the traits (`NameKey`, `NameKeySource`), the
token and the sealed name; `TenantKeyCache` implements them, so the derived keys
share the root's locked memory, admission and expiry. Tests: a name opens only
under its token and root, tokens do not link across namespaces or tenants, a KEK
rotation leaves stored names readable, a shred ends them within the TTL. No
production caller yet: slice 3.

**Slice 3 built (2026-12-23): the store.** No name and no content type reaches
the composition store in clear, on any path that writes one: a durable or a
volatile write, a bind, a multipart complete, a hydrated delta, an installed
base. ADR-040 rev 8 (§D1.1) records the format: store layout 3, record version
2, transfer version 2. An older store is refused at open.
- `tests/names_at_rest.rs` scans the store's files after each path, with a
  positive control, and checks that a wrong key is refused, not read as "no such
  name". The `@lemma:I-L7` scenario runs again; it passes on a server started
  with the binary of this slice. Mutant `I-L7.patch`: the name is stored beside
  its sealed form.
- The gateway fetches the name key before it stores a chunk and before it
  finalizes a multipart upload. A name operation on another tenant's namespace
  is refused before any key is fetched (I-T1).
- `bind_object_name` and `lookup_object_by_name` no longer put the name in their
  tracing spans.
- A content type is sealed only after the write has minted the object's id. Its
  key is present because the write itself fetched it moments before; if it
  expires in between, the object is stored and the request fails.
- Checks: `make` rc=0 (3,224 + 132 unit tests, 254 smoke scenarios); the four
  slow composition tests; the key-management feature 17/17, twice, at two
  scenarios at a time. At the default four it fails on the development machine
  in a different step each run, and so does the server of slice 2: a sync takes
  6 ms on that disk. CI's full run at the default is still to come.
No verdict change yet: slices 4 to 6.

**Slice 4 built (2026-12-23): no key is not "no such file".**
- A shred has its own error, `GatewayError::TenantShredded`: S3 410, NFS IO,
  native `FAILED_PRECONDITION`. A missing key stays retriable. S3 HEAD answered
  404 for any failed lookup; it no longer does.
- The NFS read floor also needs the tenant's name key, and NFSv3 CREATE, MKDIR,
  SYMLINK, LINK, RMDIR and RENAME now meet that floor too (owed under I-V3).
  NFS reads only an explicit "not found" as absent; every other error is one.
- RENAME retires the replicated bindings before it touches `dir_index`, and
  reports a failure there. REMOVE no longer reports success on a shred.
- Design point 8, amended: `dir_index` is not wiped when a key expires, because
  directories, symlinks and pending creates exist nowhere else. It is not
  answered from until the key is back, and a shred wipes it (within a minute on
  an idle server).
- **Found and fixed: NFSv4 CLOSE reported success for a write it had failed to
  store.** The buffered data was dropped and only the absence of the file showed
  it. A retriable failure now answers `DELAY` and keeps the open and its data; a
  final one answers `IO`.
- Still true, not changed: NFSv4 COMMIT is a no-op, so an `fsync` before CLOSE
  succeeds with the data only in this server's memory
  (`docs/operations/durability.md`).
- Mutants: `I-L7-nfs-names-outlive-key`, `I-L7-close-hides-failed-flush`.

**Slice 5 built (2026-12-23): the log refuses what is not sealed.** Both append
calls of `LogService` and the `intent_put` dispatcher check for the sealed header
and refuse anything else before it is stored. The log holds no key, so it checks
the header and not the seal: this stops a sender that skipped sealing, not one
that forges a header (D41). Mutants: `I-L7-log-takes-unsealed`,
`I-L7-intent-takes-unsealed`.

**Slice 6 built (2026-12-23): the scenarios.** `@lemma:I-L7` now tags three:
- *No object name reaches a device unsealed*: a PUT with a marked name and
  content type, a multipart completion, an NFS create and a rename, then a
  restart, a listing by name, and a scan of the data dir. The server of slice 2
  fails it.
- *A name whose key is missing is not a missing object*: keyserver stopped, 5 s
  key TTL; GET, HEAD, LIST, NFS LOOKUP and REMOVE ask for a retry, for names
  that exist and names that do not.
- The I-L4 base-transfer scenario also scans every file of all three nodes: names
  written locally, hydrated, and received in a pulled base.
- The scan reads only the data ranges of a file (`SEEK_DATA`). A node's device is
  a sparse 4 GiB file, and reading the holes took more than ten minutes.
- Listing, measured (`measure_listing_a_hundred_thousand_names`, release build,
  this machine): 100,000 names in 168 ms with every name opened, 54 ms for the
  rows alone.

**I-L7: UNBUILT to WIRED (2026-12-23).** `run-mutant.sh I-L7` fails. Obligations: 17 ENFORCED,
17 WIRED, 11 UNBUILT. Not ENFORCED: no kernel decides whether a payload is
sealed. The scenario run in CI is 51250016194.

**Adversary reviews of I-L7 (2026-12-23): nothing Critical or High; WIRED
stands.** Two reviewers, one on confidentiality and one on correctness.
Fixed before merge:
- An append refused for a missing key or a lost quorum reached the surfaces as a
  final error. NFS CLOSE then dropped the file's data, REMOVE answered OK for a
  file that was still there, and a multipart upload could not be completed any
  more. `append_error` now keeps a refusal's kind on all four paths, and a
  refused completion is taken back: the row goes, the name returns to the object
  that held it, the upload is open again, and a retry with the same parts creates
  the same object. Mutants `I-L7-append-refusal-untyped`,
  `I-L7-refused-completion-stays`.
- The leader took an unsealed intent when it asked a peer for it. The check moved
  into the decoder, which push and pull share.
- `complete_multipart` recorded the object's name in its tracing span.
- `I-L7.patch` broke reading a name too, so two scenarios failed before their
  scan. It now fails at the scan.
- NFSv4 CLOSE answers `SERVERFAULT`, not `IO`, which RFC 8881 does not allow it.

Owed from these reviews:
- A name-key mismatch stops a shard's hydrator for good, for every tenant on it,
  and is reported as a missing key. Reachable without a control plane when two
  tenants create one bucket at the same time, because a later `NamespaceCreate`
  replaces the owner. Default: the first owner stays, and the mismatch gets its
  own skip reason and alarm.
- `require_sealed` does not look at `inline_payloads`. Default: require the
  chunk envelope form there.
- One name row that does not open makes the whole listing answer "retry" for ever.
- A failed synchronous overwrite, or a rename whose source is taken meanwhile,
  loses the older binding of the target name on this node.
- `pnfs_ds_server.rs` COMMIT answers `IO` for a missing key; READ there answers
  DELAY.
- NFS write buffers outlive a shred, and those of a client that never returns are
  never freed: there is no lease expiry in `nfs4_server.rs`.
- `TenantKeyCache` has neither a negative cache nor a single flight: with the
  keyserver down every NFS request makes its own call.
- The device scan counts a file it cannot open as clean.

**Owed, found by these scenarios; the server of slice 2 does the same
(2026-12-23).**
- *A renamed file's old name comes back.* After an NFS create and a rename, S3
  LIST shows the old name again. The rename unbinds it on this node only and
  emits no delta. Likely cause, not traced: the file's own Create delta is
  hydrated after the rename and binds the name again. Default: a rename delta,
  with the "delete after rename" item, which has the same root.
- *An object's Content-Type does not survive a restart.* GET right after a
  restart answers without the type the PUT carried. Likely cause, not traced:
  the Create delta does not carry the attribute, so the hydrated row replaces the
  one that had it, and other nodes never have it. Default: carry it in the
  delta's sealed payload.

**Owed, test infrastructure (2026-12-23).** The slow test
`gateway_put_serializes_on_the_journal_mutex` failed once in CI at 1.18x against
its lower bound of 2x (run 51226952385, PR #531, which does not touch that path)
and again at 1.24x (run 51255519290, PR #532);
alone on this machine it measured 4.4x to 7.5x in five runs. It has the slow job
to itself no more than its neighbours do. In the second run
`fsync_amortises_with_a_shared_database_but_not_per_shard` failed as well, at
11.99x against 4x. Fixed on the I-V5 branch: each of the two measures up to three
times and fails only when all three miss the same bounds as before.
**Correction, same day:** the journal-mutex failures from PR #532 on were not the
runner. I-L7 had the test seal each name inside the timed section, parallel CPU
work in both arms, which took the ratio from about 7x to 3.5x here and below 2x on
CI's faster disk. The names are now sealed before the clock starts: 6.9x to 7.4x in
three runs here.

### I-V5: a read that presents a write's token — design (2026-12-23)

Architect default; the owner may reverse. Lemma `I_V5`, issue #337. No ADR is
needed: ADR-014 ("Write-ack consistency") and ADR-047 already say that an object
client gets read-your-writes from the perspective sequence it holds. Neither says
how it gets one or how a node honours it.

1. **The token.** Every successful S3 PUT, POST and DELETE answers
   `x-kiseki-perspective: <physical_ms>.<logical>.<node_id>`, taken from the
   ingress node's perspective clock after the write is acknowledged. It is thus
   not below the sequence of the write it answers. A write on the synchronous
   path has no sequence of its own and still gets a token.
2. **Presenting it.** A GET, HEAD, LIST or DELETE that carries the header meets
   the *presented floor* before its handler runs. DELETE is included because it
   resolves a name first: on a lagging node it would answer "nothing to delete".
   A malformed header is 400, never ignored.
3. **The presented floor** is the control plane confirmed now (not within the
   5 s bound), then I-V3's read barrier on every shard of the namespace. The
   barrier covers every write acknowledged before the read began, by any client,
   so it covers every write of this client at or below `p`. The value of `p` is
   not compared with anything here. A floor not met within the read budget is 503.
   A **write** that presents `p` merges it into the node's clock first (ADR-047
   §1), so an overwrite sent to a node whose clock is behind is not ordered below
   the write it replaces. A `p` more than 5 s ahead (I-T6's hard limit, taken for
   ADR-047's bound B, which has no value of its own) is 503.
4. **One place.** Both halves are one middleware on the S3 router, so no handler
   can forget one.
5. **The native surface** cannot present a sequence, so the lemma has nothing to
   hold there. Owed, not part of the verdict: a field in `ControlFields` and in the
   write responses. That changes the postcard form of every request, so it needs
   its own check of what a node of the previous version answers.
6. **Clients.** Owed: `RemoteHttpGateway` keeps the last token it was given and
   presents it on every read.
7. **Kernel and bridge.** The decision is `posix_read_floor_met`, already
   verified and called by the barrier wait. `bridge_I_V5` is new.

Not chosen: comparing `p` with a per-shard applied sequence, which would save the
leader round trip when this node is already past `p`. Intents are incorporated in
rounds per shard, and no store records "all sequences up to `p` are applied".
Cost: a read with a token pays a leader round trip per shard; one without a token
pays nothing new. A DELETE always pays it, with or without a token (below).

**I-V5: UNBUILT to ENFORCED (2026-12-23), S3 only.** Kernel `posix_read_floor_met`
(unit 16, whose README row now claims I-V5), new `bridge_I_V5`, two `@lemma:I-V5`
scenarios on a three-node cluster, unit tests for the router and the floor, five
mutants. Counter: 18 ENFORCED, 17 WIRED, 10 UNBUILT.

**Adversary review (2026-12-23): it withheld ENFORCED, and was right.** One
Critical, three High. All of these are fixed:
- *Critical, older than this item:* **an acknowledged DELETE was undone by the PUT
  before it.** A PUT is acknowledged before it is in the log, a DELETE went
  straight into the log. Deleting an object right after writing it brought it back
  on every node, for good: 37 of 40 in the review's run, 29 of 40 in the mutant's.
  This was item 1 of
  `specs/escalations/2026-12-22-late-and-stale-intents-vs-deletes-and-failed-writes.md`,
  whose default is now built: every delete meets the leader's read barrier first,
  on every surface. Cost: one barrier per delete, not measured.
- *High, older:* a GET, HEAD or DELETE of an object whose chunk could not be read
  answered "no such object". "Not found" is now a type and not a text match.
- *High:* a PUT ignored the token it presented (design point 3 above).
- *High, touches I-CS2 and I-V3 too:* a wall clock set back kept an old
  confirmation fresh for as long as the step, and "bound 0" could reuse an answer
  from the same millisecond. Confirmations now use the monotonic clock, and "now"
  is a count of rounds, so reads that wait together share one.
- *Medium:* the bridge assumed more than the code does. It now assumes the lemma's
  own client and sequence, and names what is left.

Owed from this review:
- `HEAD /{bucket}` and `GET /` answer from a set each node keeps for itself, so a
  bucket made on one node is unknown on the others. Default: answer from the
  namespace registry.
- Every barrier makes the leader gather all replicas' pending intents before it
  drains, so a steady stream of token reads, deletes or NFS requests can hold up
  incorporation on that shard, and a replica that hangs costs up to 10 s per
  round. Default: requests that wait together share one round, as the
  control-plane confirmation now does.
- A conditional PUT does not confirm the control plane for a namespace it knows.
- The 503 text names the shard and log positions.
- The step "without the token answers 404" must run within about 3 s of the read
  that confirms the node; it may flake on a slow runner.
- A write on the synchronous path has no sequence either, so a late intent can
  replace its name binding (escalation above, item 6).

**Second pass by the same reviewer (2026-12-23).** The fixes above hold, except:
- *High, blocked ENFORCED, fixed:* a DELETE without a token met the barrier only on
  the shards this node had heard of. After a split, or for a new namespace, the
  write it follows could be on another one. The delete now asks the control plane
  first, as a read with a token does (`await_floor_of_now`, mutant
  `I-V5-delete-on-older-map`).
- *High, a regression of the first fix, fixed:* many DELETEs at once answered 500
  although they had succeeded (118 of 200), because the hydrator had removed the
  object first. That is now success.
- *Cost of a DELETE*, debug build, one at a time on the leader: about 108 ms, against
  67 ms without the barrier.

Owed from the second pass:
- When the hydrator removes the object first, its chunks are not released, so their
  space is not reclaimed. Older than this item. The release cannot simply be moved:
  two deletes of one object would then release twice, which can free a chunk
  another object still uses. Default: release in the shard's state machine, when the
  Delete delta is applied.
- A client can push one node's clock up to 5 s ahead with a token. Tokens from that
  node are then refused (503) on a node whose clock is further behind, until it
  catches up. Refusal is safe.
- A cluster stopped serving reads and did not recover, once:
  `specs/escalations/2026-12-23-a-shard-stopped-answering-reads.md`.

### I-V2: a read is answered from what is in the log (opened 2026-12-23)

**Lemma:** I-V2 (clause (R)), UNBUILT, #337. Rule in force: the owner's decision of
2026-12-15 ("Owner decisions on the analyst answers"): the spec stands, the code is
wrong, and the #226 overlay is gated on incorporation. ADR-047 §6 agrees.

**What breaks it today** (read from the code, 2026-12-23). A node answers from a
write that no log holds yet in four places:
1. S3 and native writes put row and name in the volatile overlay before the intent
   quorum, and `get`, `lookup_by_name`, `name_for` and `list_names` read it.
2. NFS and FUSE writes store the row (`create_at`, `create_with_name`) before the
   synchronous emit, and delete it again if the emit fails.
3. `complete_multipart` finalizes and binds the name before the intent quorum, and
   `undo_completion` takes both back.
4. An overlay at its cap falls back to a durable row, also before the quorum.
In each, a reader can see a write that is then refused and disappears.

**Design (architect):**
- *One rule:* a row that is not in the log is held in the overlay, on every
  surface, and no read answers from the overlay.
- *A read that meets a pending row waits.* If the id or the name it asks for is
  pending on this node, the read waits until that row is incorporated or discarded,
  within the existing read retry budget (ADR-040 §D7, 1 s), and then answers from
  the store. So a PUT followed by a GET on the same node still finds the object in
  the normal case, although no answer comes from an unlogged write. A wait only
  covers the rows pending when the read began, so steady overwrites cannot hold it.
- *Synchronous writes* move their row from the overlay to the store after the emit
  has committed. Rollback becomes a discard of the overlay row.
- *Multipart completion* builds its row in the overlay too, and
  `undo_completion` shrinks to a discard.
- *Overlay at its cap:* a create is refused, retriable (503). This replaces #226's
  "never rejected". The synchronous path would break the order of writes: its row
  carries no sequence, so an older pending write to the same name would win over it.
- Writers (conditional checks, Content-Type, update, rename) keep seeing the
  overlay: `If-None-Match` must refuse a name that is being written here.
- *Without a log* (single-process fixtures) there is nothing to wait for and rows
  are stored directly, as today.

**Exit for WIRED:** a scenario in which a write that never reaches its quorum is
not visible on the node that took it, and a mutant that answers from the overlay.
**ENFORCED** also needs a kernel for "this row may be shown" and a bridge from
`hydrator_views_I_V2`'s setting to the read conjunct. Decide after WIRED.

**Slice 1 built (2026-12-23): UNBUILT to WIRED, for half of the lemma.** No client
read is answered from a write that is not in the log. The scenario failed on the
server before the change ("the leader answered from a write that is not in the log")
and passes after it. Four mutants.

*Cost, measured (debug build, three nodes on one machine, 150 PUT then GET per
node, one at a time):* a GET right after a PUT to the same node takes 48 ms on the
leader and 80 to 90 ms on the others (median), against 1 ms when the node answered
from the unlogged write. A GET of an object already in the log is not affected, and
PUT is unchanged. No GET missed its object. The first version took 103 ms, because
an idle hydrator looks at the log every 100 ms. A waiting read now wakes it
(`hydration_signal.rs`), which I-V3's and I-V5's waits use too. What is left is the
leader's round every 50 ms and the follower learning of the commit. Owed, if the
owner wants it lower: a waiting read asks the leader to start its round at once.

The in-process test world of the scenarios had a log and no hydrator, so a write was
only ever readable there from the overlay. It now runs one per shard, as every server
does.

**Adversary review of slice 1 (2026-12-23): not mergeable as it stood.** Each finding
was shown by a test that fails, on a snapshot of the change.

| # | Finding | Decision |
|---|---|---|
| N1 | `publish_pending` races the hydrator's batch: a node keeps an overwritten name, or a deleted row, for good | fix now: the write path no longer stores a row; only the hydrator does |
| N2 | A multipart completion retried after an unclear refusal holds its row for good; two DELETEs then release its chunks twice and free another object's data | fix now: a Create for a row already stored drains the held one |
| N3 | A row whose Create arrives inside a shard base, or whose native retry was deduplicated, is held for good | fix now |
| N4 | A listing waits for every held row of the namespace, also unacknowledged ones | fix now: wait for acknowledged rows only |
| N5 | A refused overwrite hides the acknowledged write before it | fix now |
| N6 | A cancelled completion leaves the upload neither retriable nor abortable | fix now |
| N7 | A waiting read uses up the hydrator's retry budget, a count, in 0.6 s instead of 10 s | fix now: at most one retry counts per poll interval |

*Done (2026-12-23), each with the review's failing case as a permanent test:*
- With a log, the write path stores no row; the hydrator does. `publish_pending` is gone, so slice 2 no
  longer owes that part for synchronous creates; deletes and renames remain.
- A held row records when its write was acknowledged. A read waits only for
  acknowledged rows, and for at most 60 s after that. An older one also gives up its
  slot when the overlay is full. This bounds what a leaked row costs a *read*.
- NFS `GETATTR` asks for one object's size instead of listing the namespace.
- *Architect default, question 3 of the review:* when the wait runs out, a read still
  answers from the store. It does not answer 503. The owner's ruling of 2026-12-15
  already gives object read-your-writes to I-V5's token, and a 503 would refuse every
  listing of a namespace for one slow write.
- *Owed before ENFORCED:* NFS serves its own write buffer to a reader by name before
  the flush, so a write that is not in the log can be read there (the pNFS DS has a
  similar buffer, not tested).
- *Moved to I-L16 (#338):* a native retry under the same key while the first intent is
  pending is acknowledged with a composition id that never enters the log, so a GET by
  that id finds nothing. The key is also matched without the tenant, so two tenants on
  one shard that pick the same key would lose the second write. *Design:* derive one
  identity from tenant, namespace, key and content, and use it as both the intent key
  and the composition id.

**Second review of slice 1 (#535, 2026-12-23): refused again, on three points.** N1, N2
(on the node) and N4 to N7 hold. All three are fixed here:

- *N3 was not closed.* A row whose delta never comes still decided conditional writes,
  after the 60 s too: `If-None-Match: *` answered 412 for a deleted name. A conditional
  write has met the shard leader's barrier, which covers every write acknowledged before
  it began. So a row older than that and still held does not count.
- *New in slice 1:* at the cap every refused create searched all 65,536 rows under the
  locks the hydrator needs (64 refused writers: 5.5 million drains/s down to about 40).
  Now one search per second.
- *Text:* "bounds every leak" and "only the hydrator stores a row" were too strong.

**Its re-check of those fixes (2026-12-23): refused once more, on one point, fixed.**
The sentence on N3 was false on a single node. `read_barrier` answered 0 by default, for a
store without Raft, "because it runs no hydrator"; since this slice the hydrator is what
fills its store. So a condition ignored the object acknowledged just before it, and
`If-None-Match: *` replaced that object (its measurement: 45 of 50 tries, 0 of 50 before).
The default of `read_barrier` and `read_index` is now the store's own tip. Test
`a_condition_without_raft_sees_the_write_acknowledged_before_it`, mutant
`I-V2-no-barrier-without-raft`. The cap and the first case of N3 hold, by its runs. It asks
for no further full review. *Consequence:* a read on a single node now waits for the
hydrator, as on a cluster; a waiting read makes it poll at once.

*Owed, by its numbers:* (3) and (4) a retried multipart completion, and two deletes of
one object through two nodes: late-intents escalation, items 7 to 9; (5)
`set_content_type` reads and writes a whole row outside the hydrator's batch, and can
bring back a row deleted meanwhile, reachable by id only; (6) a deduplicated retry makes
listings wait 1 s for up to 60 s, which goes with the I-L16 item; (7) a row evicted at
the cap loses its Content-Type; (8) a refused second flush drops the row of the first;
(9) a waiting read makes every shard's hydrator poll, and a halted one then logs an error
200 times a second; pNFS COMMIT answers IO, not DELAY, when the overlay is full. The cap
is per node, so one stalled shard makes creates on all shards answer 503: a cap per shard
is owed.

*Full scenario run on the first push (51303025789): 428 of 429.* "Advisory channel
outage does not affect data path" allows 100 ms for a write and a read. The test
world's hydrator loop slept 20 ms between polls and heeded no signal. Measured under
load: 18 ms median and 32 ms at most, against 0.7 ms and 1.1 ms once the loop is paced
as `HydratorRegistry` paces it. The failure itself was not reproduced; a stall of about
70 ms on the runner is enough to explain it.

**Slice 2, owed before ENFORCED: a prefix has no gaps.** Found while writing the row.
- A node removes a deleted row as soon as its Delete has committed. Entries from other
  nodes with lower positions may not be applied here yet, so a reader can see entry 6
  without entry 5. (Synchronous creates did the same until the review of slice 1.)
- **Built 2026-12-23, see below.** NFS rename (`unbind_object_name`) removed the old name in the local store only and
  wrote no delta. Names then differ between nodes, and from the log.
  *Confirmed 2026-12-23 with a failing test:* the new name lives only in the node's
  `dir_index`. A second NFS context over the same store, which is this node after a
  restart, finds neither the old name nor the new one. The file's composition is still
  there. So this item comes first in slice 2, ahead of the other two.
  *Design:* the delta is an `OperationType::Rename`, which every log encoding already
  carries and no code writes. Its payload is the namespace, both names and the
  composition id. The hydrator drops the old binding if it still names that composition,
  and binds the new one, in log order. The rename answers once its delta has committed.
- *Design (architect default):* only the hydrator writes the store. A synchronous
  write stays held until the hydrator has applied it. A POSIX read pays nothing for
  that, because its barrier already waits for the shard's tip. A delete and an update
  leave a held marker, so a read of that object waits instead of showing the old
  state. A rename writes a delta that moves the name.
  *Checked 2026-12-23:* nothing in production writes an Update delta; only tests do. So this is about a delete. Today
  the node that serves a delete removes the row from its store as soon as the delta commits, ahead of older deltas it
  has not applied, so its store is no prefix of the log. *Design:* it marks the object as deleted instead, the
  hydrator removes the row, and a read of the object or of its name waits for that, with the limits of a held row.
  The object's references are given up once, by the delete that set the mark.
  *Built 2026-12-23, `parity/i-v2-delete-held`:* `CompositionStore::mark_deleted` keeps where the Delete is in the log, and
  the mark ends when the hydrator has passed that entry. Reads by name and by id, sizes, listings and a second delete
  wait for it, up to 1 s, for at most 60 s after the delete. A read that runs out of that second is refused (503), not
  answered with the object (*architect default, 2026-12-23*: a late create reads as absent, but a late delete would
  read as present on the node that said it was gone). At the overlay's cap there is no mark: reads show the object
  until the Delete is applied, and its chunk references are never given up. That leaks the chunks, because only a
  release lowers a shard's count. It needs about 65,000 deletes that are not applied yet, and it is logged.
  *Adversary review (by reading), fixed:* a mark that ended when the row was gone stayed on a live object when a
  retried multipart completion created the same id again, and `If-None-Match: *` then overwrote it; a `get` beside
  the hydrator could put the removed row back in the read cache.
  *Owed, older:* `set_content_type` reads a row and writes it back beside the hydrator's commit, so a delete at that
  moment can leave a nameless row; a base installed after a split may keep a row of the parent shard (suspected).
  *Tests:* `a_read_waits_for_an_acknowledged_delete`, `a_read_is_refused_while_a_delete_is_not_applied`,
  `a_deleted_object_is_awaited_until_its_delete_is_applied`, `a_full_overlay_marks_no_delete`. *Mutants, KILLED:*
  `I-V2-delete-ahead-of-the-log`, `-delete-is-not-awaited`, `-read-skips-a-delete`, `-name-skips-a-delete`,
  `-create-ends-the-wait-for-a-delete`, `-late-delete-shows-the-object`, `-mark-outlives-its-delete`,
  `-marks-what-came-after-the-delete`.

**The logged rename (2026-12-23, `parity/i-v2-logged-rename`).** As designed, with these
choices:
- The payload is a Create's: composition id, namespace and the new name. The old name is
  not in it. The store drops whatever name the object had when it binds a new one, so the
  hydrator needs no check against the old name.
- The rename has the key of its object's Create, so both are in one shard and in order. An
  object that is gone when its rename is applied was deleted first: nothing is bound.
- A rename first meets what a delete meets (control plane, then the shard leader's
  barrier). Otherwise a write acknowledged before it could take the new name back.
- Buffered data is flushed under the old name first. On the node that did the rename, every
  handle the file has moves along, so a client that keeps the file open goes on writing it
  under the new name. A handle open on another node keeps the old name
  until that node looks the new name up.
- *Architect default:* a handle follows its name, and the last store under a name is the
  one that stays, whichever node or surface it comes from. So a flush of that other
  handle before then makes a file under the old name, or replaces one that somebody put there since.
  The other choice, refusing that flush, would drop the acknowledged write that came last.
- A directory, a symlink and a file without data have no object. Their names live in
  `dir_index` only, and so does their rename (as before).
- A file made on another node, or before a restart, can now be renamed. It was "not found".

*Found on the way, High:* writes to an NFS file that already has data lose that data
(`specs/escalations/2026-12-23-an-nfs-write-after-a-flush-loses-the-file.md`). The part
that took the name off the writer's handle is fixed here. The other part, a buffer that
starts as zeros, goes with the third item of this slice.

*An adversary review refused the first version, and was right.* Eleven findings, most with a
failing probe:
- **Critical:** a repeated rename deleted the renamed file for the whole cluster and answered
  OK. The server asks for that retry itself (`NFS4ERR_DELAY`). "The old name does not lead to
  my object" was read as "a file without data", whose rename deletes the target.
- **High:** the old name stayed on every node that had seen the file; a file created on the
  old name during the rename was moved in its place; a LOOKUP beside a flush took the name
  off the writer's handle; a rename has no order against a write in another shard.

*Fixed* by one change of design. `dir_index` now holds files with an identity, and an entry
says whether its name is kept on this node alone or in the log. For a name in the log only the
replicated index says whether it exists.

*A second review refused that version too*, with twelve findings. Most had one cause: a flush, a
rename, a REMOVE and a CREATE of one name each changed the log first and `dir_index` later, and
the rename guessed afterwards what had come between. Two files renamed onto one name could
leave the name with the wrong one; a REMOVE beside a rename deleted the renamed file.

*Fixed* by taking the guess away. `NfsContext` has one lock per name in use (`NameLocks`),
held from before the log until `dir_index` follows; a rename holds both names. Where
`dir_index` and this node's store disagree about a name, the store may be the one that is
behind, so the shard leader's barrier is met before either is believed. Also fixed: the
pNFS layout of a replaced or removed file kept the name, so its DS COMMIT took the name back; a
file with a pNFS layout no longer deletes the target of its rename. Mutants, each failing a named
test: `I-V2-names-not-locked`, `I-V2-older-object-adopted`,
`I-V2-replaced-layout-keeps-its-name`, `I-V2-layout-file-deletes-its-target`.

The lock is this node's. Two nodes that change one name at once are ordered by the log alone.

*A third review refused it once more:* the lock itself held up, and six other faults did not
need a race.
- **Critical:** a flush was skipped unless the file had grown. The rename flushes, so what was
  written in the same place afterwards was acknowledged and dropped. A flush now asks whether
  anything was written since the last one.
- **Critical:** a file that another node renamed got a second entry here with the same handle.
  A write could then be dropped. An object has one name in the log, so the file now moves to the
  name it is found under (`I-V2-renamed-elsewhere-keeps-two-entries`).
- **High:** the DS COMMIT read the layout's name and stored under it without the lock. It takes
  the lock of the `NfsContext` that granted the layout (`I-V2-ds-commit-takes-no-lock`).
- **Medium:** CREATE, MKDIR and SYMLINK over a name left the old file's layout the name.

A write through a handle without a name was dropped when the handle's object was stored already;
it makes an object of its own now (`I-V2-write-to-a-replaced-file-dropped`).

*Architect default, hard links are refused:* the second, third and fourth review each found a new
way in which a hard link lost data. A link lived in one node's memory, and the log gives an object
one name. LINK now answers `NOTSUPP` on NFSv3 and NFSv4, and `LINK_SUPPORT` is false. ADR-013 still
promises hard links and has a note that they are not built
(`specs/escalations/2026-12-23-hard-links-are-not-built.md`). The fourth review also found that a
rebuilt pNFS layout had no name until it was stamped; it keeps the name of the one it replaces.

*A fifth review passed it*, with two small faults, both fixed. A file renamed on another node took
its handles along here and not its pNFS layouts, so a DS COMMIT made the old name again
(`I-V2-layout-stays-behind`). NFSv3 FSINFO still said that hard links work. Owed, and the same on
`main` before this: a layout that was evicted or returned has no name, and a DS COMMIT after that
stores an object without one and answers OK.

*Architect decision, I-L8:* names have no order across shards, so `rename_object` refuses a
namespace with more than one shard, and NFS answers `XDEV`; the client copies and deletes. NFS
serves the bootstrap namespace, which has one shard. This is stricter than I-L8 asks, because a
later PUT in another shard would be as unordered as the rename's own target.

*Owed:* (1) An object replaced by a rename loses its name but keeps its row and chunks, as
one replaced by a PUT does. (2) `compact_shard` keeps the newest delta per key, so it would
drop the Create below a rename (and, already, below an update). No server code calls it;
*default:* it must keep an object's Create before anything does. (3) A split that copies the
log from its start applies a Create again below a rename, and a file can lose its name. Mapped
namespaces are not split today; *default:* solved with I-L17, before they are. (4) Two **nodes**
that change one file at the same moment. Two renames can both be told OK, and the later one in
the log decides. A REMOVE on one node beside a rename on another can delete the renamed file,
since a delete names the object and not the name. (5) A symlink or an empty file renamed over
a file removes that file in the log, while its own name lives on this node only, so a restart
leaves neither. (6) A write to a handle whose file was removed is stored without a name.
(7) A file that was created here, stored by another node or a data server and renamed there
is still shown here, empty, under its old name. **Renaming that stale entry onto the file's
new name deletes acknowledged data**, unless the entry has a pNFS layout. *Default for (5) and
(7):* an empty file gets an object in the log, with the write-buffer work of this slice.
(8) A file keeps one old handle per flush for as long as it has a name. (9) When the answer to a rename was
lost and someone looked the new name up before the retry, the retry answers "no such file",
although the rename is done.

Owed, found on the way: the line numbers in most older rows of the lemma table point
at the wrong line, because later work moved the code, and no gate notices.
*Default:* `lemma-obligations.py` checks that a cited line holds the symbol the row
names, and the rows are corrected once.

**The NFS write buffers (2026-12-23, `parity/i-v2-write-buffers`).** Item 3 of this slice, with
the data loss found beside it
(`specs/escalations/2026-12-23-an-nfs-write-after-a-flush-loses-the-file.md`). Tests first: nine
over the wire format, on NFSv3 and NFSv4, failed on the code before.
- *I-V2:* a READ is answered from the store. What was written through a handle of the file is
  stored first, so no reader sees data that is not in the log.
- A file has one buffer, whichever handle writes. It starts as what the file holds, loaded under
  the file's lock after the POSIX read floor, and is gone once stored.
- CREATE and OPEN open a file that exists. A size in SETATTR, CREATE or OPEN is applied and stored.
- WRITE answers `UNSTABLE` unless the client asks for more. Then it, like COMMIT and a
  SETATTR with a size, stores the file and forces the disk.

*Architect defaults:* (a) a file over NFS has at most 4 GiB - 1 (`MAX_FILE_BYTES`), because a file
is one object written from memory with a 32-bit count; past it `FBIG`. (b) GETATTR shows the stored
size: storing on GETATTR would store after every WRITE. (c) Every COMMIT writes the
whole file again. Adding only the new part to the old object is not safe while readers compute a
chunk's position from its index, unless the old part ends on a chunk boundary. (d) An exclusive
create can be repeated by its client on the same gateway, until something is written. (e) A flush
to a file that was removed or renamed elsewhere meanwhile answers `STALE` and stores nothing. This
narrows N3 (a handle follows its name; the last store wins): it does not bring a file back. (f) Data
that cannot be stored is dropped, with a new write verifier, so every client with uncommitted
data sends it again. Only `ServiceUnavailable` keeps it for a retry.

*Sixth adversary review (`3e09937e`, by reading): refused, ten findings, all accepted.* Fixed;
`ROFS`, `NOSPC` and `ISDIR` on SETATTR have no test:
- High: a flush changed the `fileid`, which a Linux client takes for another file. It comes from the
  handle now; NFSv4 `change` still moves with each store.
- High: a size or stable write that was refused stayed in the buffer and happened at the next COMMIT.
- High: data dropped on a failed CLOSE left the other writers of the file with a COMMIT that said OK.
- Medium: a COMMIT brought back a file that was gone; a buffer that could not be stored
  made the file unreadable; the first WRITE to a file created here did not meet the POSIX read floor.
- Low: `ISDIR`, `SYMLINK`, `ROFS` and `NOSPC` answered as other errors; OPEN did not report the size
  it set.
- Still owed: two nodes writing different parts of one file. The last whole-file store
  wins. *Default:* keep the written ranges and merge at the flush.

The tests had run without a log, where a store that fails leaves its row behind. A server
always has a log, so the test gateway has one now, with the real hydrator.

*Seventh adversary review (`650dde4d`, by reading): refused, three of the ten only partly closed.*
Fixed, the first three with a test that failed before:
- Medium-high: a file created here, first stored by another node and removed there came back at this
  node's COMMIT. "Created here" was not dropped when the other node's data was loaded.
- Medium: a READ failed when what another client had written could not be stored. It answers from the
  store now.
- Medium: an open handle kept reading its old object after a LOOKUP had found a newer one. Without a
  LOOKUP on this node it still did, and so did a pNFS layout; both closed the same day ("pNFS writes go to
  the metadata server").
- Low: CLOSE changed the current file handle of its COMPOUND (no test).

*Not fixed, architect defaults:* (g) each store gives the file another handle for LOOKUP and
READDIR, and so another `fileid` than the open handle has: `fstat` and `stat` disagree, and a Linux
client probably keeps two inodes. Keeping the first handle is not safe alone. A handle is
the id of an object, and after a restart or on another node it would lead to the first object, with
old data. *Default:* the log gives a file an identity of its own, with the empty files that are
planned there. Medium; every handle that is open today has the same limit after a restart. (h) The verifier is one per gateway, so one dropped buffer makes every client with
uncommitted data send it again: safe, but costly. (i) This repository's own NFSv4 client asks for
`FILE_SYNC` on every WRITE and so stores the whole file for each part; it should write `UNSTABLE` and
COMMIT once.

*Eighth adversary review (`e2ac11ed`, by reading): refused.* Two findings on this branch, both fixed: a
removed file still came back if it had been looked up between the WRITE and the COMMIT (test first),
and a READ that raced the first WRITE of a new file could answer `IO` (no test). The fourth reading of
the fix (`a57cb6e8`) said it may merge. One High finding is
older and lies below every surface: **a chunk write that lost its quorum is acknowledged without one
when it is tried again**
(`specs/escalations/2026-12-23-a-retried-chunk-write-is-acked-on-one-copy.md`). It is the next item.
- *I-L5 goes from ENFORCED to WIRED* until then, because the bridge's premise does not hold.
  **Counter: 17 ENFORCED, 19 WIRED, 9 UNBUILT.**
- Answering `ServiceUnavailable` for a lost chunk quorum was built here and taken out again: it leads the
  client straight to that retry. It comes back with the fix.
- Low, older, recorded only: S3 can answer an error for a PUT that later appears, because the chunks and the
  intent are sent together. A READ on a handle whose file was stored by another node and then removed
  answers empty or `IO`, not `STALE`.

*Mutants, each failing a named test:* `I-V2-buffer-starts-empty`, `-buffer-loaded-unlocked`,
`-one-buffer-per-handle`, `-create-replaces-a-file`, `-size-dropped`, `-read-from-the-buffer`,
`-stable-write-not-stored`, `-write-during-a-flush-dropped`, `-restart-keeps-the-verifier`,
`-commit-stores-nothing`, `-commit-skips-the-disk`, `-fileid-changes`, `-change-attribute-stays`,
`-refused-change-stays`, `-dropped-writes-keep-the-verifier`, `-unstorable-writes-stay`,
`-commit-brings-a-file-back`, `-commit-without-a-name`, `-write-behind-the-log`,
`-commit-behind-the-log`, `-created-here-stays-created`, `-read-fails-for-anothers-write`,
`-open-handle-stays-behind`, `-seen-file-comes-back`. `I-V2-update-in-place-not-flushed` is gone with
the code it changed.

*Owed:* (1) the pNFS data server's buffer has the same faults (closed: "pNFS writes go to the metadata server"). (2) A limit on all buffers
together: a client that never commits fills the memory. (3) Appending to an object instead of
writing it again, for files that end on a chunk boundary. (4) `GatewayOps for Arc<G>` drops two more
calls, and the server's S3 gateway goes through it: `set_object_content_type`, probably why a
Content-Type is lost after a restart, and `write_with_forwarding`, so an S3 PUT may never get the
forward-to-leader answer. *Default:* its own item, because both change what S3 does on a cluster,
and the first can bring back a deleted row. (5) NFSv3 times and a directory's
change attribute are constant. (6) No run with a kernel client yet.

*Found by `make` on this branch:* `kiseki-keymanager`'s `three_members_agree_on_one_key` failed once,
"did not form within 20s". Another process had taken the port between the test's choice and the
bind, and the keyserver dropped the bind error and waited. A member takes its address before it
starts a group now (`RaftRpcListener::bind`), and does not start without it; both listener paths have
a test, and the tests choose new ports and try again. An earlier version watched the
listener while it waited, and passed 720 of 720 runs under load with five such clashes; the review found
that a restarted member could be ready before its bind failed.

### I-L5: a chunk write that is tried again gets its quorum (2026-12-23, `fix/retried-chunk-write`)

**Lemma:** I-L5 (clause (D)), and I-CS1. The fault and its two forms are in
`specs/escalations/2026-12-23-a-retried-chunk-write-is-acked-on-one-copy.md`. Both were
reproduced first: a retry was acknowledged with one copy of two on three nodes, and with two
fragments of the four it takes to read the object on six.

*Built, as architect defaults:*
- **A duplicate counts only if enough nodes hold it now.** `ClusteredChunkStore::held_durably`
  asks the peers with `HasFragment` and decides with the I-L5 kernel. Without that the chunk is
  written again. This replaces the default recorded earlier today, "only once this node has seen it
  reach its quorum": a remembered fact goes stale when a peer drops its copy, and a node that got
  a fragment from another node needs no rule of its own.
  *Cost:* one round trip to the peers per duplicate chunk, not measured. A miss sends the chunk again.
- **A write names every chunk in its shard's log**, those it already had included. A row that exists only
  gains the reference. Before, a retry left no row, and so did a duplicate of another shard's chunk;
  the repair reads rows only.
- **`QuorumLost` is retryable:** S3 503, NFS DELAY with the data kept. Parts of a multipart upload too; a
  repeated part no longer counts its chunk twice.
- `ChunkOps::holds_fragment` looks a fragment up. `list_fragments` walked every fragment of the node
  under its lock, for each `HasFragment` and each repair check.

*A chunk is sealed the same way every time under one system key* (ADR-003 Rev 2: key and nonce follow
from the content), so fragments of two attempts fit together. Not across a rotation of that key: #562.

*Mutants, all KILLED:* `I-L5-duplicate-unasked`, `I-L5-absent-counts-as-held`,
`I-L5-duplicate-always-sent`, `I-L5-duplicate-without-a-row`, `I-L5-lost-quorum-is-final`.

*Adversary review of `187780c9`: may not merge.* It found the delete across buckets for real (next section),
and that no test retried **while the peers are still away**; the retry tests do now. I-L5 stays WIRED
either way: the chunk writes and the intent run at the same time, so a refused PUT's intent can surface
without its chunks (#545).

*Correction:* "a write names every chunk" does not hold for a chained pNFS commit, which leaves out the chunks
of its base. "NFS DELAY with the data kept" does not hold for pNFS, which answers `NFS4ERR_IO` (owed below).

### I-C2: each node frees its own copy (2026-12-23, same branch)

**Lemma:** I-C2 (clause (I)). **Verdict: ENFORCED → WIRED**, so the counter reads 16 / 20 / 9.

*Reproduced on three nodes, both ways round:* two buckets hold the same content, one object is deleted, and the
other object's chunk is left on one node of three. A chunk's id is the same in all of a tenant's namespaces, but
each shard counts its own references, the decrement went to the bootstrap shard whatever shard had the
row, and the delete then told every peer to drop its copy. `main` before this branch was read, not run.

*Built, as architect defaults (this settles D28d and #263's open choice):*
- **The replicated rows of all shards decide, and each node frees only its own copy.** When a row loses its
  last reference and no hosted shard has a live one, the chunk is *dying*. After a grace period (300 s,
  `KISEKI_CHUNK_RECLAIM_GRACE_S`) the node catches up with every shard's leader, looks again and frees it
  (`ReclaimSweep`, `DyingChunks`). A shard that cannot be reached postpones the pass. A delete no longer sends
  `DeleteFragment`, and no longer lowers the local count where the log counts references.
- **A node keeps what it said it has.** Bytes that arrive, and every answer that this node holds the chunk, restart
  the grace period. A write whose row took over 60 s to get into the log (or half this node's own period, if that is
  shorter) asks the nodes again. If too few still hold its chunks it sends them again, because its row is in
  the log and readers can find the object; it answers 503 only if that fails. The writer's clock is the longer of
  the steady and the wall clock, because the steady one stands still during a suspend. Nodes may have different
  periods from 120 s up; below that the node warns that all must have the same.
- **The decrement goes to the shard the delete went to.** One without a row is ignored. This reverses GH #241's
  parking: every delete meets the read barrier first, and a parked decrement took a later write's reference.
  The slow test `delete_racing_async_create_converges_refcount_to_zero` decremented without that barrier and failed
  in the first full run of #564; it now asks for it, as every delete does.
- **A multipart upload checks at completion that its parts are still held:** parts have no row until then. If one is
  gone the client must upload it again (400); if too few nodes answer it asks again later (503).

*Second review, of `5cd83861`: may not merge.* It found that a dying chunk did not count as held even after its bytes
arrived again, so a multipart upload of just-deleted content was refused for at least 300 s; that the 120 s check ran
before the append and so did not cover it, which could lose a stalled write's only fragments; that peers which did not
answer were taken for "gone"; and that the sweep took the store's exclusive lock once per chunk under a hold.
*Third review, of `de125625`:* those four fixed; no way found to lose an acknowledged write if all nodes have the same
grace period. It refused one thing: a slow write whose chunks were gone was answered 503 while its object was already
visible. Now its data is sent again. Also fixed: different grace periods, an EC slot this node has no peer for, and
the missing test that a hold ends the pass early. *Fourth review, of `81fa76c6`: may merge.* Its two small findings are
fixed, each with a test: a pass that takes longer than the grace period could free a chunk that a write asked for
meanwhile; and a full device at the second send made NFS drop its buffer (now 503, whatever the error).

*Cost:* space comes back after the grace period, not within one GC tick. The dedup gauge reads high for as long as any
object uses the content, because a delete no longer lowers the local count it multiplies by. The sweep needs every shard on every node, which holds while all nodes host all shards (D28g stage 1).

*Mutants, all KILLED by unit tests:* `I-C2-sweep-asks-one-shard`, `I-C2-sweep-does-not-catch-up`,
`I-C2-answer-does-not-renew`, `I-C2-free-without-a-second-look`, `I-C2-slow-write-not-asked`,
`I-C2-slow-write-not-sent-again`, `I-C2-slow-pass-frees-what-was-asked-for`, `I-C2-second-send-is-final`, `I-C2-sweep-asks-shards-under-a-hold`,
`I-C2-delete-tells-the-peers`, `I-L5-unreachable-counts-as-held`, `I-L5-silence-is-absence`,
`I-L5-upload-completes-without-a-part`. By the scenarios: `I-C2` (regenerated) and
`I-C2-decrement-on-the-first-shard`. *Not tested:* a real suspend, and a pause of a virtual machine that neither clock
shows; sending several pieces again.

*What keeps I-C2 below ENFORCED (read, not run):*
- Two nodes that delete the same object at once can both release its chunks.
- The delete of an inline object lowers the row of a later chunk-path object with the same content (#263).
- After a shard split a row stays on the source shard.
- **Slab pools free by the node's own count** (`requires_migration`): the compactor moves one object to a slab, the
  other nodes' count of the shared chunk reaches zero, and `gc` frees it although a second bucket's object uses
  it. Older than this branch. Default: such a pool's chunks go through the sweep too.
- Before cross-tenant dedup can be turned on, the sweep must look at every tenant's row.
- Leaks, not losses: an overwrite releases nothing, nor does a delete the hydrator applied first; aborted uploads
  and refused writes leave their chunks; so does a decrement lost to a crash. The orphan scrub never reaches its TTL.

*Owed from the review, with defaults:*
- On 4 and 5 nodes a write goes to all peers but its row lists three by hash, so the copies that counted can
  all be outside it. Default: the row lists the nodes that answered.
- A duplicate's row ignores a relocation of the chunk. Default: placement comes from the overrides first.
- pNFS answers `NFS4ERR_IO` and FUSE `EIO` for a lost quorum. Default: DELAY, and a retry in the client.
- The held check asks per piece, one after another. Default: side by side, as completion does.
- ~~A part number uploaded twice puts the data in the object twice.~~ Fixed, with a worse one beside it: next section.
- A multipart upload that runs longer than the grace period, with content that was deleted just before it or before a
  restart, can lose an early part; completion then answers 400. Default: the gateway asks for the parts of its
  open uploads while they are dying. A completion that stalls for over 60 s and finds a part gone answers 503, but
  its object is visible (as in #545); the gateway no longer has the bytes. So it is when a slow write's second send
  fails, or its client disconnects or the gateway stops before that. Default: append, check and send in a task of
  their own, which a disconnect does not cancel.
- The second send counts the chunk again on nodes that have it. Only the dedup gauge and slab pools use that count;
  in a slab pool the chunk may never be freed. After a rotation of the system key it has the fault of #562.
- A native write retried with the same 16-byte idempotency key while its first intent is pending is told success
  with an id that never reaches the log. Older. Default: answer with the first write's id.
- After a restart each tombstoned row ever made costs one store lock in the sweep. Default: prune such rows.
- Found beside it (triage of the open issues, read, not run): the hydrator skips a delta it cannot decrypt for
  good (`DeltaCodecError::Undecryptable` → `PermanentSkip`), so a node with a wrong key can miss an acknowledged
  write (I-CP6, #368). Default: halt and alarm; skip only a shredded tenant's deltas.

**Multipart parts were joined in the order they arrived (2026-12-23).** Found while fixing the doubled part. S3 clients
upload parts side by side, so an object could be acknowledged with its data in the wrong order, on every surface that
has multipart (S3 and native). Every test uploaded in order. An upload now has each number once, in the order of the
numbers, and of two parts with the same number the later one.
- Test: `parts_make_the_object_in_the_order_of_their_numbers` (over HTTP; it read `ten.old.one.two, again.ten.`
  before). The 6-node multipart scenario now sends its parts last to first, and one of them twice.
- Mutants, KILLED: `multipart-parts-in-arrival-order`, `multipart-part-twice`.
- Objects written before this fix cannot be told apart from good ones. There are no installations.
- Adversary review (by reading): right for the parts an upload has when it completes. Not covered: "later" is the part
  that was *stored* last. If a client sends a part again with other bytes and the first send finishes after the second,
  the old bytes win. The list of parts and their ETags, next, closes that; its priority goes up. Also owed: a replaced
  part's chunk is never freed; part numbers 0 and above 10,000 are accepted; a completion sent twice answers 500; the
  NFS client backends (no caller) still join a repeated part twice.
- Owed: `CompleteMultipartUpload`'s list of parts is ignored, natively too. S3 makes the object from the listed parts
  only and refuses one whose ETag does not match. Default: do that; a completion without a list takes every part.

**Issues closed (2026-12-23, agreed with the owner):** #107, #109, #110, #115, #124, #129, #132, #133, #138, #177,
#200, #207, #208, #226, #228, #229, #239, #266, #273, #335, #364, #370, #371. #339 and #363 stay open: no
scenario for NFS over TLS and no reload of the revocation list, and no single test from the CLI shred to a refused read.

**Open points filed (2026-12-23, asked for by the owner):** #540 to #563, one per escalation without an
issue and one per owed list. #544 to #547 are not marked low priority: conditional writes across nodes,
late intents, multipart ownership (D35) and clock quality (I-T6).

### Raft transport: a reply that never comes (2026-12-23)

Not a lemma: progress (P). Found while looking for the cause of the shard that
stopped answering reads (escalation of the same date). A replication call had no
time limit, so one lost reply ended replication to that peer for good. A heartbeat
that openraft gave up on left its connection behind, and the next one read the late
reply. Both fixed in `tcp_transport.rs`, each with a test that fails without it.

An independent review of #534 refused the first version, and was right:

- **Its own new fault:** a dropped heartbeat took its connection along, the server went
  on serving it, and one stuck shard used up its peer's 256 connections in about two
  minutes. *Fixed:* the server ends a Raft call when its client goes.
- **A flat 10 s was wrong both ways:** longer than an election, which freezes a leader
  that steps down, and too short for a 32 MiB batch below 3 MB/s, which would then
  never arrive. *Default now:* 1 s plus 1 s per MB for a replication call, 120 s plus
  the same for a snapshot. Constants, not settings, until someone needs another value.
- **Older:** a stopped follower's storage error was read as a partial success. *Fixed.*

What is owed is listed in the escalation.

### A blocked worker stopped a shard for good (2026-12-23, `fix/retried-chunk-write`)

Not a lemma: progress (P). Two of three full runs in CI on the I-C2 branch hung in the
12,000-object scenario; `main` had passed ten. It was not a flake: the branch's sweep made
an older deadlock likely. Cause, proof and fix are in
`specs/escalations/2026-12-23-a-shard-stopped-answering-reads.md`, which it probably explains
as well (#548). The scenario passed on its own, in a debug build and in release, because
it ended before a sweep was due.

*Checked (2026-12-23):* with both loops at 1 s the server from before the fix hangs, and the fixed one passes 2 of 2.
Mutant `raft-blocking-call-holds-its-worker`: killed. `make` rc=0; slow unit tests 37 of 37. The full
suite in CI on this commit passed: 432 of 432 scenarios, and the slow tests (run 51426946792). Merged as #564.

*Adversary review, after the merge (by reading):* the fix is right and covers every Raft call, and **the same
deadlock was possible through the view store's lock**, which the stream processor held while it waited for the
log. Fixed on the pNFS branch; see the escalation. So "the cause is found" said too much. Left as they are:
`create_shard` blocks a worker too, but waits only for its own new store; `stop_committer` could hang, at process
exit only.

*Kept for next time:* a scenario that fails twice in the same way is a fault until a stack
says otherwise; and a local run repeats CI only with a disk as fast as CI's and with the
features that run before it.

### I-V2: pNFS writes go to the metadata server (2026-12-23, `parity/i-v2-pnfs-buffer`)

*What was wrong.* Read, not run. The data server collected writes in a buffer of its own:
- It starts empty whatever the file holds, READ is answered from data that is not in the log, a WRITE that
  arrives during a flush is dropped, the write verifier never changes, and one client's DESTROY_SESSION empties it
  for all.
- ADR-039 lists every node as a mirror. A client reads from one mirror and **writes to all of them** (RFC 8435), so
  N data servers each collect the file, and each stores it.

*Architect default (ADR-038 rev 4, amends D5 and D5.1; the owner may reverse it):*
1. LAYOUTGET for writing answers `LAYOUTUNAVAILABLE`. The client then writes through the metadata server, whose
   buffer was reviewed in #539. A data server refuses WRITE and COMMIT; its buffer, its redirects and the names on
   layouts are deleted.
2. A client can now read through a layout and write past it, and the layout names the object from before. So a data
   server answers READ only while the object's name still leads to it, checked after the I-V3 read floor; else
   `STALE`. LAYOUTGET names the object the handle leads to now, and answers `LAYOUTUNAVAILABLE` for one that no name
   leads to. This closes "and so does a pNFS layout" in #539's list, on every node.

*Why not the alternatives:*
- One mirror, on this node, sharing the NFS buffer: my first draft. ADR-039 A1 records that a single mirror made a Linux
  client loop on LAYOUTGET and LAYOUTRETURN, and no kernel client runs here.
- Repairing the buffer: with N mirrors it needs a commit across nodes. #74 lost data twice this way.
- Refusing was in the code before, as a stopgap (#76, 2026-05-17), and #74 names it as one way to close.

*Cost:* two lookups per READ on a data server, not measured. No parallel writes, but there were none: each write
went to every node.

*Built.* `GatewayOps::is_current` (`current_name` since the second review; default: no; `Arc<G>` passes it on) meets the POSIX read floor, takes the object's
name from the replicated index and looks the name up again, because a write that is acknowledged and not applied yet may
have taken it. LAYOUTGET and the data server's READ both ask it. `pnfs_write_buffer.rs`, its metrics, its setting
`KISEKI_PNFS_DS_BUFFER_CAP_BYTES`, the redirects and the names on layouts are gone.
- I-PN2, I-PN3 and I-PN7 said that a data server writes; amended. The proven list of operations
  (`is_allowed_ds_opcode`) no longer has WRITE and COMMIT, and its proof is redone for nine operations.
- Tests over the wire format, one or two nodes on one log: `tests/pnfs_layouts.rs`; all four failed before. The six
  `@ds-write` scenarios looked at the buffer; three `@pnfs-writes` scenarios look at what a client gets.
- Mutants, all killed: `I-V2-ds-reads-replaced`, `I-V2-layout-to-write-with`, `I-V2-layout-of-an-unnamed-object`,
  `I-V2-current-name-ignores-pending` (survived until it had a test of its own), `I-V3-ds-read-skips-floor`.
  Five mutants of layout names are gone with the names.
- **Not checked:** what a Linux client does on `STALE`. No kernel client runs here.

*Adversary review (`d3c26f36`, by reading): fix first.* Each was reproduced by a test that failed, then fixed:
- A client that got `STALE` and went back to the metadata server **read the replaced bytes there**, and their size,
  through the handle it had open. READ, GETATTR and LAYOUTGET now follow the file's name when the object is no longer
  current. This was #539's open point too.
- A layout was granted while a WRITE to the file was answered and not stored. LAYOUTGET stores it first, as READ does
  (`I-V2-layout-before-the-writes`).
- LAYOUTGET with the id of another tenant's file answered `DELAY`, that of no file `LAYOUTUNAVAILABLE`
  (`I-T1-layout-tells-of-a-foreign-file`).
- The invariants and the proven list still allowed writes; changed before the review arrived.

*Second review, of those fixes only (`20f8ffbc`, by reading): fix first.* Tests failed, then fixed:
- A file that was replaced **and then removed** elsewhere still gave its old bytes through an open handle. A removed one
  answered size 0 to GETATTR, and `IO` to READ after a second of waiting. Both now answer `STALE`, on v3 and v4
  (`I-V2-removed-file-still-answers`, `I-V2-removed-file-is-an-io-error`).
- After a rename elsewhere, a handle followed the *old* name to whatever file took it, as in a log rotation. The gateway
  now says which name leads to the object, and the handle moves along with the rename (`GatewayOps::current_name`,
  `NfsContext::open_file`; `I-V2-open-file-keeps-its-object`, `I-V2-open-file-takes-the-old-name`).
- GETATTR said 0 for a file created here and written elsewhere, where READ gave its bytes (`I-V2-created-file-stays-empty`).
- A repoint in progress could be missed; the object that the lookup returns is used now. No test: the gap has no wait in it.

*Left, all need a file identity in the log (the next I-V2 step):* a file that is renamed and then replaced before this
node is asked about it cannot be told from one that was only replaced, so the handle follows the old name; one that is
removed and created again under its name is taken for the same file; a flush can store a buffer over such a new file.
*Owed, low, older:* READ on the metadata server with an unregistered `<id><zeros>` handle answers at once for another
tenant's object and after a second for none; the caller must know the UUID.

*A test step that waited for nothing.* "every follower has received the fragment" compared the leader's counters
with 1. They run since the cluster started and scenarios share it, so a follower's copy could arrive after the scenario had dropped
it (red in CI on #565, run 51431664854, second attempt). It asks the followers now. The first attempt was red on
the throughput scenario, a known flake; every scenario passed in one of the two. #565 merged on that and on its
required checks.

*Accepted, architect default:* a layout that a client already holds shows an UNSTABLE write only after its COMMIT. NFS
promises other clients no more than that, and the writer has it in its cache.
*Owed:* a READ or GETATTR through a handle asks the name index once more than before; not measured. The read floor
covers the shards this node knows, so for up to 5 s after a split a replacement on the new shard could be missed; all
POSIX reads share this. `base_composition_id` and `base_bytes` of a write have no caller left in production.


### I-V2: files, directories and symlinks are in the log (opened 2026-12-23, `parity/i-v2-files-in-the-log`)

**Found, both with a failing test:**
- **High, silent data loss.** The NFS server ignores the directory a client names. CREATE (v3) drops the handle, and LOOKUP,
  REMOVE, RENAME, READDIR, MKDIR and OPEN never look at it. `a/x`, `b/x` and `x` are one file, and what is written to one
  replaces the others. Test: `files_of_one_name_in_two_directories_are_two_files`: three files, written differently,
  all read back as the last one. No step before this caused it.
- **High.** MKDIR, SYMLINK and the CREATE of a file nothing is written to yet are answered OK and are in no log. No other
  node has them and a restart loses them. ADR-013 says a symlink is "stored as inline data in delta", so
  the code is wrong and not the spec. Test: `whatever_was_created_is_there_on_every_node`.

Both break I-V2 as stated: a read answers for a key with a state the log never had.

*Design, step A (architect defaults, 2026-12-23; the owner may reverse any):*
1. **A name in the log is the path from the namespace root**, `a/x`, as an S3 key is. A name inside a directory is that
   directory's present path, a slash, and the name. An empty name, `.`, `..` and a name with a slash are refused (`INVAL`).
   A handle that is not a directory is refused (`NOTDIR`), and one of a removed directory is `STALE`.
2. **A row says what it is:** file, directory or symlink. The kind is in the Create delta and in the stored row. A directory is a row
   without bytes; a symlink's bytes are its target. A directory's handle is its row's id with a marker, so it means the
   same on every node and after a restart.
3. **CREATE, MKDIR and SYMLINK answer once the log has them.** This costs one commit per CREATE, which the pending handle was
   made to save. ADR-013 says NFS is synchronous, and an acknowledged file that a restart loses is worse.
4. **CREATE and MKDIR over a taken name are judged by the log's order,** as `If-None-Match: *` is for S3.
5. **READDIR lists one level.** It reads all names of the namespace, as today.
6. **RMDIR of a directory with something in it is `NOTEMPTY`.** A create on another node at the same moment can leave a file without a
   directory: S3 still has it, and NFS has it again after a MKDIR. *Accepted.*
7. **Renaming a directory with something in it is `XDEV`** for now, so `mv` copies. In one shard it can become one delta later.
8. **S3 and native listings show files only.** *Accepted:* a key `a/x` from S3 is not reachable over NFS until someone makes
   the directory `a`. Today READDIR lists it as one name with a slash, which clients refuse.

*Adversary review of this design (`557092b7`, by reading): change first.* Adopted, architect defaults:
- **Order.** A1: the full path is the name, directories still in memory; no format changes. It closes the data loss alone.
  A2: one format change, MKDIR and SYMLINK in the log. A3: the empty CREATE. B: file identity.
- **Point 4 was wrong and would have lost data.** `If-None-Match: *` is judged in the receiving node's store, not in the log
  (#544). An empty Create that lands after another node's stored file would replace it. A Create carries its condition,
  "absent" or "still object X", and the hydrator judges it when it applies it; the gateway looks who has the name
  after its own entry is applied. This needs the one shard NFS has, and is refused with more.
- A flush names the object it replaces, and applying it removes that row. Otherwise each created file leaves an empty,
  nameless row that listings show.
- The exclusive verifier goes in the Create and in the row, so a retry on any node finds its own file. MKDIR and GUARDED retries: owed.
- A prefix with names below it is a directory. Components NFS cannot express are left out of READDIR and logged by RMDIR.
- By the row's kind: S3 GET, HEAD and DELETE of a non-file answer as absent; a PUT over a directory is refused; layouts and
  data servers refuse non-files.
- A create holds its directory's name lock shared; RMDIR and a directory's rename hold it alone. Across nodes the orphan is accepted.
- The pseudo-root has the root's path, except for LOOKUP of `default`.
- A2 also reserves mode, uid, gid and mtime in the format, so it changes once. Owed there: an index by parent directory (a READDIR
  reads every name of the namespace), and a change value for directories (a client caches a listing for too long).
- Point 7 needs a dated note in ADR-013, which promises an atomic rename.

*Step B, after it:* a file identity in the log, so a handle survives a rename together with a replacement (see "Left" above).

*Owed, found on the way:* the FUSE client over an embedded gateway stores its files without a name (`fuse_fs.rs`,
`name: None`). Names and directories live in the mount only, so another mount does not see them.

**Step A1 built (2026-12-24).** The NFS server honours the directory a client names, in versions 3 and 4: LOOKUP, CREATE,
OPEN, MKDIR, SYMLINK, REMOVE, RMDIR, RENAME, READDIR and READDIRPLUS. A name in the log is its full path.
- *Fixed with it:* MKDIR and SYMLINK replaced whatever had the name, now `EXIST`. RMDIR removed files and full directories, now
  `NOTDIR` and `NOTEMPTY`. A directory's handle was made from its name, so after `mv old new; mkdir old` two directories had one
  handle. Failures of MKDIR and RMDIR were all `IO` or `NOENT`.
- *Lock:* a name is locked alone and its directory shared, so a file is never made in a directory that is being removed
  or renamed on this node.
- *Tests:* module `directories` in `nfs_write_buffers.rs`, over both versions; `a_directory_is_locked_while_a_name_in_it_is`;
  `no_name_is_made_in_a_directory_that_went_meanwhile`. A race of 200 creates against 200 RMDIRs never reached the window
  (both lock mutants survived it), so the last two decide it without luck.
- *Mutants, all killed:* `I-V2-nfs-ignores-the-directory`, `-directory-not-locked`, `-full-directory-goes`, `-full-directory-moves`,
  `-directory-into-itself`, `-new-name-in-a-gone-directory`, `-directory-handle-from-its-name`, `-removed-directory-still-answers`,
  `-mkdir-replaces`, `-name-of-two-components`, `-v4-lists-the-root`; regenerated: `-create-replaces-a-file`, `-names-not-locked`.
  Removed: `I-PN1-legacy-write-offset` (data servers take no writes since #566) and `I-V1-delete-unfloored` (the same rule is
  tested by `I-V5-delete-unfloored`).
- *Adversary review of the code (`7c43eeef`, by reading): seven findings, all fixed.*
  - High: our own NFSv3 client sent 16 zero bytes as the root directory, which worked because the server did not look. It now
    asks for the root with MOUNT. Test: `remote_nfs3.rs`, over TCP.
  - High: RMDIR trusted this node's store, which may not have a rename into the directory yet, so an acknowledged `d/x` could lose its
    directory. It meets the read floor under its lock now (mutant `I-V2-rmdir-on-a-store-behind-the-log`).
  - Medium: the path is found before the lock. If the directory was renamed and another one made in its place, the operation
    hit the new one. It is refused with a retry now (mutant `I-V2-another-directory-came-instead`).
  - Medium: no test sent OPEN in a subdirectory (mutants `I-V2-open-ignores-the-directory`, `I-V2-open-of-a-bare-name`).
  - Low: OPEN with CREATE and CLAIM_FH made a file without a name, now `INVAL` (mutant `I-V2-file-without-a-name`); SETATTR on a removed
    directory is `STALE`; a listing test compared against an empty server.
- *Existing data:* files that were made in a directory before this step are in the log under their bare name, so they show in the
  root. There is no installation to migrate.
- *Limit until A2:* directories are still in this node's memory. After a restart, or on another node, `a` must be made again before
  `a/x` is reachable over NFS. Its bytes are in the log and S3 reads them.
- *Left for A2:* `whatever_was_created_is_there_on_every_node` still fails and is not in this step.

*A step of the chunk scenarios did not check what it claims.* "node-2's local fragment for the chunk is dropped" ignored the answer
to its requests. In CI run 51447981918 the copy was there again, or still, and the read needed no other node. Which of the two is
not known. The step now drops until the copy stays away for half a second, and fails otherwise.
