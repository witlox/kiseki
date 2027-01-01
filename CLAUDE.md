# Kiseki

Distributed storage system for HPC/AI workloads. 22 production Rust
crates (+ 2 test-only crates: `kiseki-acceptance`, `kiseki-profile`),
56 ADRs (55 Accepted, 0 Proposed, 1 Rejected — ADR-046; the last eight Proposed ADRs were settled against `specs/theorem.md` 2026-12-15, all accepted, five after amendment), 232
invariants across 23 families (`I-A8` added by G48, 2026-12-28; ten added by `theorem.md` G52, 2026-12-26: rights inside a tenant, half built; before that four by `theorem.md` G34 and three by G39, Phase 23e, 2026-12-15; other counts 2026-12-13).

Formal verification (`verification/`, `make verify-lean`) has three parts.

- **28 in-place Anneal units** (`cargo-anneal v0.2.0-alpha.17`) verify 169
  live production Rust functions against MIR: `0` duplicated `.rs` files in
  `verification/`, `0 sorry`, `taint_reasons: []`.
- **10 mechanized Lean 4.35.0 protocol modules** have **81** constructive
  theorems replayed through `nanoda_bin`. Four more were retired on
  2026-12-15.
- **The mechanized theorem** (`verification/theorem/`, 45 modules) has **23**
  replayed theorems plus **85** replayed bridge theorems:
  - `kiseki_safety` proves T∧O∧D∧R∧I∧N∧A, plus (A)'s `π_adm` line and (Z), from 52
    lemma hypotheses: 34 for (T)–(A), 12 for (N) and `π_adm`, and 6 for (Z). (N) is
    proven symbolically, under symbolic Ax-C as a hypothesis.
  - `reference_satisfies_all` shows some execution in F meets every
    hypothesis, non-vacuously.
  - `rev1_breaks_N` shows that ADR-003 Rev 1's key derivation (a DEK
    from the master key alone) falsifies (N), while meeting every other
    lemma. So I-K4's derivation half is necessary.
  - (Z) says that inside a tenant rights decide (G52). `everybody_breaks_Z`
    shows that a system that lets everybody of a tenant through meets every other lemma of (Z) and violates it.
  - (P) is stated and **not proved**.
  - Assumed, not proved: the lemmas themselves, computational soundness of
    the symbolic reading, nonce uniqueness, and no timing channel. See
    `specs/theorem.md` §8.

`verification/verify.sh` `REPLAY_DECLS` is the single source of all these
figures. It has 189 entries; the `Kiseki.Theorem.*` ones are the theorem's
and the bridges'. Derive the figures from the array, not from this
paragraph. See `docs/architecture/formal-verification.md`.

**Each protocol module was bridged to the theorem or retired (Phases 23b
and 23c, 2026-12-15).** A bridge maps the module's model into the abstract
one and proves an abstract lemma *from the module's own theorems*. All ten
surviving modules are bridged, most conditionally, and four are retired.
- Claims a module's theorems do not support were dropped from its README
  row.
- Bridges that contradicted the spec produced G35a–c rather than a weaker
  proof. G35c amends I-CP6 against ADR-040; see
  `specs/escalations/2026-12-15-hydrator-exhausted-retries-advances-past-an-acked-write.md`.
- Stating (N) found G36a–d. The `KeyEnvelopeSeparation` bridge review
  found that ADR-003's tenant KEK wraps no secret, so crypto-shred cannot
  hold; see `specs/escalations/2026-12-15-tenant-kek-wraps-no-secret.md`.
- Per-module verdicts are in `specs/implementation/enforcement-parity.md`
  Phases 23b and 23c.
- No module is bound to production Rust. A bridge makes a module
  Specified-and-Proven against the theorem, never Enforced.

**Lean coverage has two figures. Quote the claimed one.** `python3
verification/invariant-attribution.py --coverage` computes both and
excludes `verification/theorem/` by rule: a lemma hypothesis that names an
ID assumes the invariant, it does not prove it.

- **161 of 232 invariants are claimed** by a README row that the
  attribution gate checks.
- **185 of 232 are named** by some `.lean` file (2026-12-29). This includes docstring
  mentions whose claims the review dropped.

Before the bridge review the figures were 201 claimed and 202 of 211 named.
The drop is the review working: retired modules, plus claims no theorem
supported. It is not lost proof. The 71 unclaimed IDs are:

- 6 of the family `I-Acc` (2026-12-26), of which 2 are lemma hypotheses; `I-Acc2` to `I-Acc5` are claimed by unit 27.
- 9 deliberately not mechanized: `I-Auth2`, `I-FUSE-5`, `I-FUSE-6`,
  `I-K11`, `I-K13`, `I-NG27`, `I-O3`, `I-O4`, `I-O7`.
  `verification/README.md` §"Invariants deliberately not mechanized" gives
  the reason per ID.
- The other G34 invariant (`I-V5`, `I-L16` and `I-L17` are claimed since 2026-12-23, -24 and -25), which is named only as a lemma hypothesis.
- `I-A4`, `I-O2`, `I-O5` and `I-WA5`: their only proven functions had no use in the running system and left the proofs (Phase 30, 2026-12-29).
- `I-K21` (Phase 23e, G39a), named only as a lemma hypothesis.
- `I-O10`, `I-Auth6` and `I-K22`, added 2026-12-19 for the owner's D26
  decisions. They are Π obligations with no Lean model yet; their code
  landed first, in PRs #418–#420.
- 47 dropped by the review: 42 in Phase 23b, plus `I-X1`, `I-K3`,
  `I-WA4` and `I-CC2` in Phase 23c, less `I-L1` and `I-L2`, which
  `DecoupledAckRaft` now supports (Phase 23f), plus `I-V1`, `I-V3`,
  `I-A3`, `I-Auth1`, `I-L15` and `I-D2`, which their Anneal units do not
  support (Phase 24 step 2), less `I-CP6`, which `HydratorCompactionGap`
  supports again as amended by G35c (Phase 24 step 6), and
  less `I-V1` and `I-V3`, claimed again by the log-shard and view-pin
  units (2026-12-22). `I-TQ` and `I-DI` now have no claim
  at all.

**Neither figure is proof depth or enforcement.**

**Do not lead with the family figure.** It went complete → incomplete →
complete inside 2026-12-14 without the proofs underneath changing. Today 0
of 23 families are fully claimed and 20 partly. Phase 23c's trims took X,
WA and CC from full to partial.

The gate, `verification/invariant-attribution.py`, reports **180 claims
supported, 0 unsupported, 0 allowlisted** across 38 rows. It was 228
across 38 rows before the review.

On 2026-12-14 the gate was fixed: it had read `cells[3]` for every README
row. That cell is the claims column for a unit row but the **trailing empty
cell** for a protocol row. As a result every protocol module contributed
zero claims while still counting as scanned, and the sweep read as perfect
because it had nothing to check. **A row whose claims cannot be located is
not a row that passed.**

A protocol row's haystack is its own `.lean` file, so the gate confirms
only that a module *names* an ID. The bridges in `verification/theorem/`
are what show a module's theorems *support* the lemma.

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

**All 161** proven functions are in the finished programs (2027-01-01: `nm` on
debug builds of the server, the keyserver, the admin tools, the client with all its features and the C library,
where the linker has dropped what no entry point leads to). This is the figure to quote. `verification/linked-kernels.py` counts it (`make linked-kernels`, and CI on every PR) and fails for a function that is in no program; there is no list of exceptions.
`kernel-coverage.py` counts by names and one step deep, and is too kind:
it says **161/161** referenced from production (0 orphaned,
0 allowlisted, 0 wrapper-only, 0 test-only), re-measured 2027-01-01, after
`cxi_pre_decode_dos_admitted` gained its caller in the sealed link (tested over TCP, never run on CXI), and before that
`trusted_compute_config_admissible` gained its caller `kiseki_control::crypto_boundary` in the server (clients that decrypt what they read), and before that
`circuit_breaker_allows_request` came into the server with the client of a tenant's own Vault (its name had been found before), and before that
`staging_within_bounds` gained its caller in `kiseki-client stage` (its caller before was in no program), and before that
five of `client_cache_kernel` gained their callers in the mount's disk cache (four of their names had been found before), and before that
`resolve_tenant_requested_shards` came into the server with `kiseki_control::first_shards` (a tenant's admin makes a bucket with several shards; its name had been found before), and before that
`can_merge_adjacent_shards` and `combined_under_quarter_ceiling` gained their caller `by_itself` in the server (merges that begin by themselves), and before that
`should_split_3d`, `ratio_floor_satisfied_milli` and `next_placement_backoff_secs` gained their caller `by_itself` in the server (splits that begin by themselves), and before that
`quota_op_admitted` gained its caller in the gateway, and before that
`compression_allowed` gained its callers in the server's control plane, and before that
`rewrap_progress_is_done` and `rewrap_ready_for_atomic_switch` gained their caller `cluster_control::key_counts` in the server, and before that
five of `advisory_policy_kernel` came into the server with the advisory policy (their names had been found before), and before that
the five of the mount's bridge came into the client (the names had always been found), and before that
`fenced_write_check_order` gained its caller `kiseki_log`'s leases, and before that
`can_evict_draining_node`, `node_state_transition_valid`, `node_is_voter_replacement_eligible`, `is_cross_shard_exdev` and `skew_abs_ms` came into the programs and `extent_end_saturating` left the proofs, and before that
Phase 30 gave eleven functions callers and took ten that others had superseded out of the proofs, and before that
`batched_audit_should_emit` gained its caller `kiseki_advisory`'s `BatchedAuditCounter`, and before that
`migration_within_concurrency_cap` and `is_consumer_stalled` gained their callers `kiseki-server`'s `drain_queue` and `kiseki_log`'s `member_behind`, and before that
`is_system_disk_hard_breached`, `select_threshold_under_disk_pressure`, `classify_threshold_reason_code` and `is_system_disk_soft_reached` gained their caller `kiseki-server`'s `inline_threshold`, and before that
`can_remove_device_state` gained its caller `kiseki_chunk`'s `Evacuator`, and before that
`classify_write_rpc_mode`, `hint_payload_admissible`, `node_bindings_state_consistent` and `extent_end_fits` gained their callers in the native API, the advisory service and the devices, and before that
`can_shred_with_compliance` gained its caller `kiseki_keymanager::retention::check`, and before that
the new `pin_keeps_dropped` came with its caller `kiseki_log`'s `pins`, which asks the other pin functions too, and before that
the three of `audit_retention_kernel` came with their caller `Ledger::may_remove`, and before that
the four of `rights_kernel` came with their caller `kiseki_common::rights`, which every
surface asks since 2026-12-27, and before that
the new `key_before` and `key_in_range` came with their caller
`key_in_shard_range_bytes32`, and before that
the new `intent_follows` and `intent_enters` came with their callers
`state_machine::follows` and `Settled::enter`, and before that
`shred_detection_latency_bound_ms` gained its caller `key_watch::watch`, and
`hydrator_admits` its caller `CompositionHydrator::poll`; the
changes below are as of 2026-12-22, after
`effective_staleness_ms` gained its production caller
`await_object_read_floor` (test-only 29 → 28), and before that the new
`posix_read_floor_met` gained its caller `await_posix_read_floor`; before,
139/158 on 2026-12-21, after the drain
unit's new `voter_removal_keeps_floor` gained its caller `drain_driver::plan`;
before, 138/157, after the new
unit's `reclaim_permitted` gained its caller `ReclaimFence::reclaim_allowed`
and the log unit's new `next_delta_sequence` its caller `append_delta_inner`; earlier, 136/155 on 2026-12-20, after
`stream_open_admitted`, `lease_acquire_on_node_allowed`,
`node_eligible_for_new_layout`, `workflow_ref_write_policy_outcome`,
`pnfs_fh_valid_on_ds` and the new `pnfs_fh_valid_on_ds_legacy_stripe`
(Phase 19b), then `next_monotonic_inode` and the new
`inode_successor_exists` (Phase 19a) gained callers; then
`fabric_binding_admitted` was added (D38b S3a), which the gate counts
live through the S3d handler although nothing mounts that handler until
step 2d; then the gate stopped counting a `use` as a
caller and started parsing `pub(crate) fn`, which moved
`can_remove_device_state` to wrapper-only and `shard_code_accepts_writes`
and `is_consumer_stalled` to test-only; then `shard_code_accepts_writes`
gained a production caller, `ShardState::admit_write`) — not an
enforcement figure. A proof does not imply a caller.

BDD acceptance: **408 scenarios executed by Tier 2**, all passing (push
run 50588431341 on `main`, `f54bbc49`, 2026-12-20; the figure is the run
log's, not a header count). Tier 2 was **red on `main` from `b2a3a6bb`
(2026-12-19) until #455**: the I-A6 tuning step still matched one exact
audit description after that commit split it into `: requested` and
`: applied` (runs 50569504061, 50572882764, 50577901344). Earlier it was
green on 2026-12-18 (push run 50348130651, `a42451d4`). On 2026-12-13 it was RED (`62e1f71`: 368 pass + 2 fail;
GH #99, since closed). The throughput scenario
(`multi-node-raft.feature:279`) is a known flake that has needed
`gh run rerun --failed` before.

Four scenarios carry `@flaky` and so get `acceptance.rs:779`'s two
retries — D-10 cross-stream (`multi-node-raft.feature:472`), 6-node EC
PUT (`chunk-storage.feature:192`), NFSv4 10KB write/read-back
(`nfs4-rfc7862.feature:49`), and one `@deferred-feature` scenario that
never runs (`device-inventory.feature:102`). The rotating failures are
not among them, so they retry zero times.

**The count reconciles exactly** (2026-12-18, tags read per scenario,
feature-level tags included): 433 scenario headers, minus the one
`Scenario Outline` plus its 6 `Examples` rows = 438, minus **37
`@deferred-feature`**, minus 1 `@e2e-deferred` = **400**. Run 50348177112
executed 399 because its tree predates the drain-abort scenario.

Only **95 of the 433 carry `@integration`** (2026-12-18; 64 of 402 on
2026-12-13) — the tag the 2026-04 depth
sweep was built around no longer describes most of the suite, so every
per-tier figure in `specs/fidelity/INDEX.md` rates a sixth of it. And
**1,877 of 3,639 step definitions are unreachable from any scenario**
(`python3 verification/unbound-steps.py`): a step existing says nothing
about a scenario exercising it. Cross-node steps do drive
real multi-node clusters via `ClusterHarness`
(`tests/steps/cluster_harness.rs`) against spawned `kiseki-server`
binaries; in-memory stores remain in the single-node and domain step
files, and Phase 18f found fabricated depth witnesses among them.

Workspace tests: **2,976** in Tier 1, plus **33** `#[ignore = "slow:…"]`
(both re-measured 2026-12-18 by the commands below; the history that
follows is of the 2026-12-14 figures, 2,854 and 31)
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

CI splits the Tier 1 tests across two invocations (`ci.yml:184-185`):
workspace minus `kiseki-chunk-cluster` (2,852 on 2026-12-18), then
`kiseki-chunk-cluster` alone (124). The split dodges a process-wide rustls CryptoProvider clash in the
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
work recorded through Phase 23f; Phase 24, pulling code and tests to
the theorem lemma by lemma, opened 2026-12-15 and closed 2026-12-17;
Phase 25, the MVP, brought 8 safety lemmas to ENFORCED, closed 2026-12-17; the lemma gate reads 30 ENFORCED, 22 WIRED, 0 UNBUILT of 52 (2026-12-29: I-WA5 UNBUILT → WIRED (a tenant is told how much of the memory for unstored files it uses itself, and nothing about others; a workflow belongs to the tenant that declared it; ADR-021 §12); 2026-12-28: I-V4 UNBUILT → ENFORCED (a client of the native API pins a namespace, and reads it as it was then at every node for up to 5 minutes; the shards keep what was deleted since for as long; ADR-060); I-A8 UNBUILT → ENFORCED (a record of a data operation leaves the audit log when its time is over or there is no room for more, never under a hold, and the log says up to when; new bridge `bridge_I_A8`; all together take a tenth of a disk at most since 2026-12-29, and with a pipeline none leaves before the tenant's receiver has it, G54; the log's own events leave after a year, or six where HIPAA applies, G55); I-NG7 UNBUILT → WIRED (every request over S3, the native API, a mount, NFS and pNFS is on record once, with who it was, or the audit log says of which node and time records are missing; the tenant's admin reads them); I-Acc2, I-Acc3 and I-Acc5 WIRED → ENFORCED (an audit of the tests, what it missed, and bridges from the proven decision; that every surface asks it stands on tests); I-Acc7 UNBUILT → WIRED (owner, group, mode and the NFSv4 ACL are a view of the rights list, and to set one changes the list or is refused); 2026-12-27: I-Acc4 WIRED → ENFORCED (a bucket policy is stored, and narrows what the lists give, whichever protocol asks); I-Acc1 UNBUILT → WIRED (the native API takes a token of the tenant's own provider, and the request acts as the identity in it; an S3 client trades one for a short-lived key); I-Acc4 PROVEN-ONLY → WIRED (every surface is decided by the proven function); I-Acc2, I-Acc3 and I-Acc5 UNBUILT → WIRED (every operation of every surface is judged by the rights that the tenant's admin sets; over NFS a certificate that is made from a token, or a Kerberos ticket, carries the identity since 2026-12-28); 2026-12-26: six lemmas of the new clause (Z) came in as UNBUILT; the built ones are the same 42; I-CC12 WIRED → ENFORCED (the FUSE mount works through the server's POSIX verbs, so the server has the names, and a wipe takes them out of the mount and the kernel with the content; the client overwrites the memory it frees); 2026-12-25: I-C2 WIRED → ENFORCED (the log counts no reference for an inline object, and its delete gives none up; the bridge speaks of the rows of all shards); I-L5 WIRED → ENFORCED (a refused write does not reach the log; a chunk is found where and as it was stored after the cluster has grown; a rotation of the system key takes no fragment away; whole copies count on the nodes of the row only); I-L16 WIRED → ENFORCED (a flush, rename or removal that the server sends again keeps its sequence, and the log takes a sequence once; one request is one write, G49; a scenario kills the leader under load and finds no write twice); I-L14 UNBUILT → ENFORCED (the upper shard takes the keys of the lower one: one cut in a log, one join in the other, then the map; no acknowledged write is lost or doubled while clients go on writing; bridge `bridge_I_L14`); I-L17 UNBUILT → WIRED → ENFORCED (a split is reserved in the control plane, cut at one position of the shard's log, and then put in the map; no acknowledged write is lost or doubled while clients go on writing; the map, the log and the cut ask one proven function which side a key is on; bridge `bridge_I_L17`); 2026-12-24: I-L16 UNBUILT → WIRED (the log takes an intent once, by the kernel's `intent_enters`, and a batch only in the order of its sequences, by `intent_follows`; a multipart completion that is tried again takes effect once; new bridge `bridge_I_L16`); I-K9 UNBUILT → ENFORCED (a HIPAA tag bounds how old an object read may be, whatever the namespace prefers; the rule in the spec was `max` and is `min`, G47); I-CC12 UNBUILT → WIRED (a FUSE mount drops a tenant's content when its key is destroyed, or not confirmed for 300 s); I-A3 UNBUILT → WIRED (an audit record's text is a type that takes no plain string); I-V2 WIRED → ENFORCED (a node takes no log entry that does not follow what it holds, all that is said about a name is in one shard, and a node that cannot tell the shard refuses the write; bridge `bridge_I_V2`); 2026-12-23: I-C2 ENFORCED → WIRED (a delete in one bucket took the bytes of another bucket's object with the same content; each node now frees its own copy after looking at all shards); I-L5 ENFORCED → WIRED (a chunk write tried again after it lost its quorum was acknowledged without one; fixed, but a refused write's intent can still surface); I-V2 UNBUILT → WIRED (no read is answered from a write that is not in the log); I-V5 UNBUILT → ENFORCED (an S3 write answers with a token, and a read that presents it meets I-V3's barrier; new bridge `bridge_I_V5`; every delete now meets that barrier too, because an acknowledged DELETE could be undone by the PUT before it); I-L7 UNBUILT → WIRED (the composition store holds names and attributes sealed, the log refuses an unsealed payload); I-A7 UNBUILT → WIRED (every produced event class is recorded before it happens, the control-plane leader's relay of a forwarded command included; classes nothing produces are gated); 2026-12-22: I-V1 WIRED → ENFORCED (the same round and kernel keep the boundary at or below every replica's view; new bridge `bridge_I_V1_members`); I-L4 WIRED → ENFORCED (the watermark round gathers learners as well as voters, so pruning never passes a learner's hydrator; new bridge `bridge_I_L4_members` from the round's kernel); I-T1 UNBUILT → WIRED → ENFORCED (the gateway's tenant-ownership checks call the verified kernel; S3, NFS and pNFS DS refuse another tenant's certificate at the handshake; a cross-tenant scenario over native and S3 kills both mutants); I-V3 WIRED → ENFORCED (the drain seals a voter before removing it, FUSE rides POSIX verbs, FUSE over HTTP refused); I-CS2 WIRED → ENFORCED (control-plane, bootstrap-shard and own-shard confirmation close the unknown-namespace finding); before that, I-CS2 UNBUILT → WIRED (the object read floor, D27b as an architect default; ENFORCED withheld on an adversary finding); I-V3 UNBUILT → WIRED (the POSIX read barrier); 2026-12-21: I-T3 UNBUILT → WIRED (#503), I-V1 UNBUILT → WIRED (views are log consumers), I-WA8 UNBUILT → WIRED (advisory lifecycle audit), I-N3 WIRED → ENFORCED through the drain unit's `voter_removal_keeps_floor`, I-C2b WIRED → ENFORCED through the new reclaim-fence unit, I-L3 WIRED → ENFORCED through the log unit's `next_delta_sequence`; before, 9/17/19, unchanged since 2026-12-20; item selection now targets verdict flips); Phase 28, node drain and eviction, in progress). Its target — not a description of
today — is parity between Specified, Proven and Enforced: every proven
rule with a live production caller and a falsifiable test, every
specified invariant either enforced or explicitly marked unbuilt, and
gates that cannot go green without having run. Read it for what was
decided and what is in flight; read `specs/escalations/` (46 files as of 2026-12-18, counted by `ls specs/escalations | wc -l`; read each Status line, the formats vary) for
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
   definitions, axioms (the failure model), eight safety clauses plus
   progress, and a lemma index giving every invariant exactly one role
   (52 safety lemmas, 23 progress, 9 corollaries, 77 refinements, 71 policy
   obligations). Read it before the invariants; an invariant that
   contradicts a clause is wrong. The safety clauses (T)–(A), (N) included, are mechanized and derived from the lemmas; (P) is stated, not proved.
4. `specs/invariants.md` — 232 invariants across 23 families (the lemmas)
5. `specs/architecture/module-graph.md` — crate/package structure
6. `specs/architecture/api-contracts.md` — per-context interfaces
7. `specs/architecture/enforcement-map.md` — invariant → *intended* code
   location. Design intent, **not** a report of what ships: rows are
   UNVERIFIED by default. 18 of its 118 family-table rows carry a verdict;
   100 have never been checked, and **no row has ever been marked
   ENFORCED**. The 11 rows that cited a Go tree that was never written are
   fixed (2026-12-12); **~15 still name symbols with zero repository
   occurrences** (`rebuild_view`, `LayoutManagerOps`,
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
- `specs/assumptions.md` — 76 tracked assumptions
- `specs/failure-modes.md` — failure modes (P0-P3)
- `specs/adversarial-findings.md` — analyst adversarial findings
- `specs/findings/architecture-review.md` — architect adversarial findings
- `specs/cross-context/interactions.md` — data paths and failure cascades

## Pre-commit

Run `make` before committing. `make verify` is an alias for `check`
and runs **eighteen** targets, not four: `rust-fmt-check`, `rust-clippy`,
`test-fast`, `arch-check`, plus **fourteen** Python gates —
`kernel-coverage`, `invariant-attribution`, `unit-source-integrity`,
`unbound-steps`, `self-witnessing-steps`, `adr-impl-refs` (ADRs must not
cite implementation that does not exist), `adr-mirror`
(`docs/decisions/adr/` must be a byte-exact copy of
`specs/architecture/adr/`; fix with `make docs-sync`), `theorem-sync`,
`lemma-index`, `lemma-obligations` (one evidence row per safety lemma,
no verdict above its evidence; Phase 24), `absent-producers` (the I-A7
event classes nothing produces still have no producer),
`audit-sources` (every labelled source of audit text is an accepted one; I-A3),
`requester-table` (every operation of a surface has its row in ADR-059 D6, and who
asks is decided at a listener only) and
`kernel-bridge-sync` (a
kernel predicate restated in a bridge is byte-identical to its Anneal
unit's `Spec.lean`; Phase 24 — the fast pre-check; the binding check is
`verify.sh`'s Lean link step, which proves each restatement equal to the
unit's own definition by `rfl`). Derive the list
from the `check:` line rather than trusting this count.

Twelve of the fourteen are regex heuristics over source text — strictly weaker
than the proofs they police, and the only thing connecting the proofs to
shipped code. `adr-mirror` and `kernel-bridge-sync` are the exceptions:
they compare bytes, so they are exact. It exists because the two ADR trees are hand-maintained copies and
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
