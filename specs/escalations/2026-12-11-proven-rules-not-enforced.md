# Escalation: proven rules that do not govern the shipped code paths

**Status** (2027-01-02): **closed.** B1, B2 and B4 to B6 are built (`may_be_taken_out`;
I-C2b ENFORCED; "A drained node's voter slots move to caught-up learners";
`HintSize::fits`; `admit_stream`). B3 is met in another way, by I-A7 and I-NG7 (G58).
The list of what does not block was not looked at again.

**Earlier status** (triaged 2026-12-15 against `specs/theorem.md`, from this file's own text; not re-verified against code): **open** — B1 (`I-D5`) now has ADR-050 rev 2 and B2 (`I-C2b`) ADR-051 rev 2, both accepted 2026-12-15 and unbuilt; B3 (`I-A4`), B4 (`I-SF3`/`I-N3`), B5 (`I-WA16`) and B6 (`I-NG11`) are enforcement gaps with no ADR. Clauses: (D) B1, B4; (I) B2; (A)/(I) B3; Π/(P) B5, B6.

**Date:** 2026-12-11
**From:** auditor (Anneal/Lean 4 boundary audit, `cargo-anneal` @ `anneal-v0.2.0-alpha.17`)
**To:** architect
**Method:** `cargo anneal skill boundary-audit`, run as an isolated read-only
auditor with no prior session context
**Severity:** 4 shipping blockers (B1–B4) + 2 contract breaks (B5–B6). Pre-existing;
surfaced by the verification work, not caused by it.

## Finding

The proof artifacts are sound. All 24 Receipt v3 files are untainted, sandboxed
(`linux_bwrap`), single-axiom (`[propext]`), `0 sorry`; every `sources[].sha256`
matches the on-disk kernel byte-for-byte and every recorded replay-binary digest
matches the installed toolchain. No `UNSOUND` finding and no Anneal tool defect.

The defects are on the other side of the boundary: **a proven rule is not an
enforced rule.** In the cases below the kernel predicate is correct and
verified, and production either decides the same question by hand — sometimes
differently — or does not decide it at all. Because the predicate has no live
caller, the proof passes regardless of what the shipped path does, so nothing
detects the divergence.

Several are reachable only through a *dead wrapper*: the rule is called, but by
a function that nothing invokes. `verification/kernel-coverage.py` could not see
this before 2026-12-11 (it measured one hop); it now reports depth-2 candidates
via `--report`.

---

## BLOCKING

### B1 — I-D5: `RemoveDevice` deletes a device holding live chunks

- **Proven:** `crush_placement_kernel.rs:108` —
  `can_remove_device_state(state, n) = state == 4 && n == 0`
- **Dead wrapper:** `crates/kiseki-chunk/src/evacuation.rs:41` →`:49`
  (`DeviceRecord::can_remove`) — zero callers repo-wide.
- **Shipped:** `crates/kiseki-server/src/storage_admin.rs:598-608` checks only
  `device_id.is_empty()`; `kiseki-chunk/src/store.rs:820` and
  `persistent_store.rs:1213` then strip the device from its pool with no
  `DeviceState` and no chunk-count check.
- **Failure:** `RemoveDevice("dev-7")` on a `Healthy` device holding N chunks
  returns `Ok`. Every chunk with extents on dev-7 becomes unreachable through
  any pool. No evacuation, no refusal. The proven rule would have refused.

### B2 — I-C2b: namespace retention holds do not block physical GC

Two disjoint hold registries; the verified rule sits on the unused one.

- **Proven:** `tenant_policy_kernel.rs:132` —
  `can_gc_chunk_with_hold(refcount, is_held) = refcount == 0 && !is_held`
- **Dead wrapper:** `crates/kiseki-control/src/retention.rs:78-79`
  (`can_gc_chunk`), keyed on **namespace** holds — zero callers.
- **Shipped:** `SetRetentionHold` writes the namespace registry
  (`grpc/control_service.rs:366-379`), but the live GC path
  (`kiseki-server/src/runtime.rs:1389` → `persistent_store.rs:962`,
  `store.rs:704`) filters on **per-chunk** `retention_holds`, and nothing in
  production ever calls `ChunkOps::set_retention_hold`.
- **Failure:** an operator sets a litigation/HIPAA hold on namespace `trials`;
  the GC task reclaims every refcount-0 chunk in it on the next pass. Blocks
  any retention or compliance claim.

### B3 — I-A4: the audit log is not a delta-GC floor

- **Proven:** `shard_kernel.rs:29` (`is_delta_gc_eligible`) and
  `audit_policy_kernel.rs:46` (`audit_consumer_allows_delta_gc`) — both orphans.
- **Shipped:** `kiseki-log/src/watermark.rs:54` `gc_boundary()` takes
  `watermarks.values().min()`, consumed at `raft/state_machine.rs:798` and
  `store.rs:457`. The only consumer registered in production is
  `HYDRATOR_CONSUMER` (`raft_shard_store.rs:1467`); `"audit"` appears as a
  watermark key **only** in a `#[cfg(test)]` fixture (`raft_shard_store.rs:2363`).
- **Failure:** hydrator advances past seq N while the audit exporter sits at
  N-500; the next `AdvanceWatermark` truncates 500 deltas the audit log never
  captured. Unrecoverable gap, and the I-A5 safety-valve marker never fires
  because nothing consults it.

### B4 — I-SF3 / I-N3: learners promoted to voters with no catch-up gate

- **Proven:** `node_drain_kernel.rs:91` —
  `can_promote_caught_up_learner(applied, committed) = applied >= committed`
  (orphan).
- **Shipped:** `kiseki-control/src/node_lifecycle.rs:499-502` calls
  `add_learner(replacement)` immediately followed by
  `replace_voter(target, replacement)` with no applied-vs-committed wait.
  `kiseki-raft/src/membership.rs:131-141` gates `PromoteVoter` on learner-set
  membership only. (`raft_shard_store.rs:1643` is a post-promotion leader wait
  that times out and proceeds anyway.)
- **Failure:** drain promotes an empty learner into the voter set; it counts
  toward quorum without holding the committed suffix, so a subsequent failure
  can elect a leader missing acked writes. Durability-grade.

### B5 — I-WA16: proven rule rejects, shipped rule silently truncates

`telemetry_budget_kernel.rs:86` (`hint_payload_admissible`, orphan) documents
"excess tuples are rejected outright — never silently truncated".
`kiseki-advisory/src/policy.rs:196` `cap()` returns `(self.max_bytes, true)` —
it truncates. No tuple-count or serialized-byte admission gate exists;
`MAX_PREFETCH_TUPLES_CEILING` and `MAX_NON_PREFETCH_HINT_BYTES` have zero
non-kernel references. Direct contradiction, in the weaker direction.

### B6 — I-NG11: per-tenant stream cap is client-side, and inverts at `cap == 0`

**Update 2026-12-19: the server half is fixed** (Phase 18g B6, branch `parity/native-stream-cap`): `ServerImpl::admit_stream` calls `stream_open_admitted` before both streaming write handlers buffer anything; the client's `cap == 0` reading is still owed. The original finding follows.

`native_gateway_kernel.rs:48` proves `stream_open_admitted(active, max) =
active < max`, documented as enforced "at the proto-handler boundary BEFORE
staging buffer allocation" (orphan). Production enforces it in
`kiseki-client/src/native/stream_slot.rs:52` — a **client-side** CAS loop a
hostile tenant simply skips. The server's `max_streams_per_tenant`
(`kiseki-gateway/src/native/server.rs:71,141`) has no read site outside the
builder. Semantics also differ: production reads
`cap_per_tenant > 0 && current >= cap`, so `cap == 0` means *unlimited*, while
the proven rule at `max == 0` rejects everything.

---

## Non-blocking divergences (confirmed, bounded)

| # | Invariant | Divergence |
|---|---|---|
| N1 | I-L15 | `shard_topology.rs:205` routes last-shard-inclusive; `kiseki-log/src/store.rs:333` rejects half-open. A key of exactly `[0xFF;32]` routes then fails on append (p ≈ 2⁻²⁵⁶). Separately `raft/openraft_store.rs:424-431` — the live path — does **no** range check. |
| N2 | I-CC7 | `kiseki-client/src/cache.rs:495` returns L1 without checking `shred_detected` or `hash_verified_at_fetch`. Plaintext stays servable post-shred for up to one probe interval, and nothing bounds that interval in code. |
| N3 | I-L12 | `select_min_leader_node` (`shard_topology.rs:120`) is a dead wrapper; `kiseki-log/src/auto_split.rs:106` hardcodes `NodeId(1)`. |
| N4 | I-L13 | `merge.rs:110-138` checks adjacency + not-busy only. `check_merge_ratio` (`merge.rs:275`) has zero production callers. The `<25%` utilization gate has no production source. |
| N5 | I-T1/I-T4 | `iam::check_org_id_isolation` and `iam::can_access` are dead. Worse: `AccessRequest::is_active` (`iam.rs:138-142`) calls the verified rule with the **tenant-isolation conjunct hardcoded `true`** — a public authorization API with its proven same-tenant requirement stubbed out. Latent, not yet exploitable: no live caller. |
| N6 | I-A3 | `web/admin_extra.rs:2540,:2814` return tenant-scoped audit events by query param with no approval check; the I-T4 approval gate is N5's dead code. Mitigated by the firewalled-admin-plane deployment model. |
| N7 | I-K5 | `crypto/src/shred.rs:56` `check_shred_allowed` is test-only; the live `api_keys_shred` endpoint (`admin_extra.rs:2933`) emits a force-override event and returns OK with no hold-release check. |
| N8 | I-NG14 | Shipped rule is strictly *stricter*: production rejects every lease acquire while draining; the proof admits `ttl_ms <= quiesce_remaining_ms`. Liveness-only. |
| N9 | I-NG19 | Proven classification keys on `required_for_writes` — a field with zero repo occurrences. `mem_gateway.rs:2724-2758` buckets `{absent, valid, invalid}` and always accepts. |
| N10 | I-WA5 | Proven `max(5, policy_k)`; `advisory/src/telemetry.rs:134,164` hardcodes `K_ANONYMITY_THRESHOLD = 5`, so a higher configured k is ignored. |
| N11 | I-NG22 | `fuse_fs.rs:521,652,750` are bare `self.next_ino += 1` — panic under `overflow-checks`, wrap to 0 in release. See S2. **Implemented 2026-12-20 (Phase 19a)**: `inode_successor_exists` appended and proven (unit 23, body 10); all three sites allocate through `allocate_ino`, which refuses with ENOSPC at exhaustion and steps with `next_monotonic_inode`. Correction: with `overflow-checks = true` in the release profile, the bare `+= 1` panicked in release too; it did not wrap. S2's echo stays in the frozen predicate by the plan's decision 2 and is carried by `specs/escalations/2026-12-20-ing22-spec-echo-and-unwitnessed-boundaries.md`. |
| N12 | I-PN1 | `pnfs_fh_valid_on_ds` requires `stripe_index == 0`; the DS PUTFH path (`pnfs_ds_server.rs:441-468`) does not check it and `:503`/`:590` deliberately accept non-zero. **Not exploitable** — `stripe_index` is inside the MAC payload (`pnfs.rs:213-232`) — but spec and code disagree on what is valid. Decision taken 2026-12-11: split into `..._whole_segment` (4 conjuncts) and `..._legacy_stripe` (3), wire both, DS selects per `fh.stripe_index`. **Implemented 2026-12-20 (Phase 19b)**: `pnfs_fh_valid_on_ds_legacy_stripe` appended and proven (unit 22, body 7); the existing `pnfs_fh_valid_on_ds` kept its name per 19b. PUTFH classifies the handle once with `fh_shape` and applies exactly one predicate; READ and WRITE use the same classifier for their offset math. |
| N13 | I-CC11 | `client/src/staging.rs:43-58` defines `max_depth`/`max_files` as config; `record_staged` performs no bounds check and the getters have no non-test callers. |
| N14 | — | Four proven rules guard policies that **do not exist in code**: `trusted_compute_config_admissible` (`crypto_shred_policy`: zero occurrences), `classify_write_rpc_mode` (`MAX_SINGLE_STREAM_BYTES`: zero non-kernel refs; no RPC tiering), `cxi_pre_decode_dos_admitted` (nothing size-checks a `CxiAttestationEnvelope`), `epoch_admissible_in_window` (`min_retained_epoch`/`shredded_before_epoch`: zero occurrences — the crypto-shred epoch fence is unimplemented; production uses set membership at `crypto/src/keys.rs:146`). |
| N15 | I-B2 | `client/src/ffi.rs:84-87` documents only `seed_addr` but `:127` writes `*handle_out`. Every sibling export documents its out-pointer. Concrete UB for a C caller passing a misaligned or read-only `handle_out`. Comment-only. |
| N16 | I-B4 | `kiseki_ffi_check_slice_ptr`'s `# Safety` ("points within a live caller allocation") is weaker than `FfiSliceSafetyPre` (`isInBounds alloc off len`). A doc-compliant caller can fall outside the theorem. No runtime consequence — the function never dereferences. **Fixed 2026-12-20 (Phase 19c)**: the `# Safety` text now states the in-bounds precondition and that a caller outside it is outside the theorem. |

## Specification quality

**No vacuity.** 23 of 24 units use `specs := ⟨fun _ _ => True, property⟩`, which
is maximal-admission rather than vacuous, and `Boundary.lean:251` applies
`safetyPre` only when `body.isUnsafe`, so it is correctly moot for safe scalar
bodies. Every unit carries an explicit non-vacuity witness theorem. The 153
spec-named identities exactly cover every `pub fn` in the 22 crate-scope
targets — **the 153 figure is accurate**.

**S2 — one genuine anti-echo failure (I-NG22).**
`SatisfiesING22NextInode (last next) := (last < u64Max → next = last+1 ∧ last <
next) ∧ (last = u64Max → next = 0)`. The stated invariant is a *never-reused*
monotonic inode allocator; the second conjunct copies the Rust `else { 0 }`
branch verbatim, so on the one input where the invariant can break, the spec
blesses the reuse instead of requiring fail-closed, and the proof is trivial
there. Per `spec-authoring`, fix the spec (require fail-closed) and then the
code — do not leave the echo.

**S3.** N8, N9, N10, N12, B5 and B6 encode contracts production contradicts.
Per `spec-authoring` Step 1 these should have been raised as Intent Decisions
before the specs were frozen.

## Documentation accuracy

**D1 — `specs/architecture/enforcement-map.md`.** Of 137 data rows: **11 cite a
`control/pkg/...` Go tree that does not exist** (lines 75, 77, 92, 97, 114, 121,
122, 155, 174, 179, 184); ~15 name symbols with zero repo hits (`rebuild_view`,
`encrypt_chunk` — the real API is `ChunkCipher::seal`, `crypto_shred` — really
`shred_tenant` in another crate, the `kiseki-keyserver` binary, `CachedTenantKey`,
`DrainNode`/`CancelDrain` RPCs — drain is HTTP-only, `trigger_transfer_leader()`,
`GetNamespaceShardMap`, the whole `LayoutManagerOps` trait, `pnfs_topology_event_lag_total`,
`RAFT_INLINE_MBPS`); and 19 deep-read rows are **not enforced**, corroborating
B1, B3, B4, N3, N4 plus I-T2 (no quota check on any write path —
`check_quota_consumption` has zero callers), I-D2 (the `DeviceStateTransition`
audit event is constructed only inside a `#[cfg(test)]` fn), I-A6, I-V4 (no pin
reaper — `expire_pins` is test-only), I-L6/I-L11 (no background evaluators),
I-N1/I-N5 (drain state is an in-process mutex, not control-plane Raft).

The map needs a **Proven / Enforced** split; it currently reads as if every row
is enforced.

**D2 — `verification/README.md` invariant attribution.** At least **24 claimed
invariant IDs appear in neither the unit's `Spec.lean` nor its target `.rs`**.
Worst: unit 23 claims `I-NG1..I-NG17` where the kernel covers the
non-contiguous `{NG6c, 9, 11, 12, 14, 18, 19, 22, 24, 26, 28}` — wrong in both
directions; unit 15 claims `I-K1..I-K8` where `I-K1` is client-side encryption
and cannot be a scalar predicate; unit 21 claims `I-Auth4, I-B1, I-B3, I-K13,
I-NG4`, none present; unit 14 claims `I-T4c, I-X1, I-O3`, none present.
`CLAUDE.md`'s "covering all 19 invariant families" rests partly on these.
Unit 12's `max(4, ceil(1.5*N))` is also wrong — `compute_initial_shards_u32`
computes `max(min(multiplier*N, cap), floor)` with integer multiplier
(default 3, `shard_topology.rs:40`).

## Disclosed boundary (not defects — recorded for completeness)

`experimental: true`, `observed_anneal_unstable_features:
[capture_alpha, mir_ast, mir_semantics]`, and the two-entry alpha `deferred`
baseline on all 24. `correspondence_provenance.applicable: false` on all 24 —
**source-to-binary correspondence is not established by these receipts**.
`CrateTheorem` completeness of `p.bodies` is an external obligation of the
capture producer (`Boundary.lean:292-297`), covered by the "faithful pinned
compiler capture" assumption. `BodyVerified` proves `WellFormed` (no UB) only —
termination is not implied (`Boundary.lean:240-241`); the kernel specs do assert
`¬ Diverges`, so termination holds for the 153 named ids and nothing else.
`kernelsPassed: ["con-ron"]`, `paranoidQuorum: false` — one independent kernel,
not a quorum.

**Configuration.** All 24 captured at `overflow_checks: false,
debug_assertions: false, panic: unwind, edition 2021,
x86_64-unknown-linux-gnu`. `[profile.release]` leaves overflow-checks and
debug-assertions at their defaults, so **release matches on the semantically
relevant axes**; the dev/test profile (`overflow-checks = true`) does not. Under
`overflow_checks = true` MIR carries `Assert` terminators whose failure is not
`WellFormed`, so these proofs establish no-UB under **wrapping** arithmetic, not
absence of overflow panics. Every arithmetic op in all 21 kernels was
hand-audited and is guarded, so no overflow is reachable — but
`kiseki-block/src/extent_kernel.rs:16` claims "Never traps or wraps … under
`overflow-checks = true`", a configuration no receipt covers. Reword, or capture
a second receipt with `overflow_checks: true`.

**Correction and resolution, 2026-12-20 (Phase 19c).** "Release matches on
the semantically relevant axes" is wrong. `[profile.release]` has set
`overflow-checks = true` since the first commit (`726351c8`), as have `dev`
and `test`, and release uses `panic = "abort"` while every receipt records
`"panic": "unwind"`. **No shipped build is the MIR that was proven.** Where a
contract pins an operation's result exactly, that operation still cannot
wrap; the rest rests on this audit, which covered the 21 kernels of
2026-12-11 only. The extent
doc comment is reworded (it now credits the guard, not the receipt), and
`docs/architecture/formal-verification.md`, which claimed the proofs exclude
"integer overflow traps", is corrected. Whether to capture receipts with
`overflow_checks: true` is owed as D37.

## Settled during this audit (no action)

- **`request_sha256` mismatches a raw file hash on all 24** — this is Anneal's
  canonical request encoding, not tampering. Confirmed by regenerating
  `inplace_pnfs_security_kernel` locally: the regenerated receipt reproduced the
  committed `request_sha256` exactly (`3626ceab…`), while a raw `sha256sum` of
  `request.json` gives `596a8ef3…`.
- **`capture_sha256` is NOT reproducible** — two runs over byte-identical,
  unedited sources produced `5d921939…` and `e9894a31…`. Any receipt-staleness
  gate must therefore use `sources[].sha256` (verified reproducible), never
  `capture_sha256`. `verify.sh` step 3 now does exactly that.
- **No receipt field records the `cargo-anneal` version.** `toolchain_identity`
  pins Lean and the capture binary only, and the locally built binary
  self-reports `0.0.0-dev` rather than `0.2.0-alpha.17`. Consider recording it.

## Coverage and confidence

24/24 receipts audited on every in-scope field, all source digests recomputed,
all replay-binary digests matched. 145/145 kernel `pub fn` enumerated and
classified by two independent censuses. ~22 proven-vs-shipped rule comparisons;
the remaining ~131 identities were **not** compared. ~12 reachability chains
hand-verified — the dead wrappers listed here are a **lower bound**. 40
`enforcement-map.md` rows deep-read, 97 path/symbol-checked. 3 `Spec.lean` read
in full, 24 mechanically checked. The protocol modules
(`verification/protocols/*.lean`) were out of scope: only the gate around them
was audited, not the 24 theorems or their models.

Not run: Miri, `anneal-mir-eval probe`, any Lean `#check`. Not checked: whether
the 321 BDD scenarios or 31 e2e tests already cover B1–B3 (a scenario that sets
a hold, or removes a populated device, and asserts refusal would catch them).
