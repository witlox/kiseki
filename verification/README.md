# Kiseki Formal Verification Suite (`anneal.rs` + Lean 4)

This directory contains Kiseki's machine-checked formal verification suite combining:

1. **28 In-Place Rust MIR Verification Units** built with Google's [**Anneal**](https://github.com/google/anneal) (`cargo-anneal v0.2.0-alpha.17`), capturing compiled MIR directly from **180 live production functions** under `crates/` and replaying total-correctness proofs inside a standalone, sandboxed Lean 4.35.0 kernel (`linux_bwrap`, ExecSeal Tier 1) with **zero duplicated `.rs` files** in `verification/`.
2. **10 Mechanized Lean 4 Protocol Modules** (`verification/protocols/`) proving **81 replayed theorems**: decoupled ack and durability, chunk refcount convergence, hydrator compaction-gap safety, shard drain, slab tiering, key/envelope separation, native-gateway semantics, advisory isolation, boot order and the composition overlay. All are independently replayed through `leanexport` + `nanoda_bin`. Four modules were retired on 2026-12-15 by the Phase 23b bridge review: `BlockJournalCrash`, `TierQuotaAccounting`, `DeviceInventoryBudgets` and `AuditOrderingAndAvailability`.
3. **The mechanized theorem** (`verification/theorem/`, Phase 23 of `specs/implementation/enforcement-parity.md`). It contains:
   - `specs/theorem.md`'s abstract model and failure model;
   - a symbolic security layer for (N);
   - every §4 line as a Lean definition, 32 of 32. `theorem-sync.py --final` keeps the definitions in step with the spec.

   **13 theorems are replayed**:
   - `kiseki_safety`: T∧O∧D∧R∧I∧N∧A∧Z and (A)'s `π_adm` line follow from 52 lemma hypotheses under symbolic Ax-C. Each hypothesis is generated from its `invariants.md` row by `gen_lemmas.py`;
   - `reference_satisfies_all`: some execution in F meets every hypothesis;
   - `safety_from_lemmas` and `n_from_lemmas`: the two halves of the derivation;
   - `reference_satisfies`, `reference_lemmas` and `ref_NLemmas`: satisfiability;
   - `witness` and `n_witness`: non-vacuity;
   - `rev1_breaks_N` and `rev1_other_lemmas`: ADR-003 Rev 1's key derivation, a DEK from the system master key alone, meets every other (N) lemma and still falsifies (N). The derivation half of `I_K4` is therefore necessary, not idle;
   - `names_item_is_needed`: a name's lookup token shows when the name is used again, so (N) would be false if D12 did not declare it (§7 G45).

   (P) is stated in `TheoremProgress.lean` and not proved.

   `lemma-index.py` checks `theorem.md` §5 against the derivation's signatures.

   **85 bridge theorems** are replayed too (`Bridge*.lean`). Forty-two map one protocol module each into the abstract model and prove an abstract lemma from that module's own theorems. Forty-three, in twelve `Bridge*Kernel.lean` files (Phase 24 step 2, Phase 25, the reclaim fence and drain floor of 2026-12-21, the POSIX read floor of 2026-12-22 , the presented-sequence floor of 2026-12-23, the hydrator's next delta and the log's intent order of 2026-12-24, the shard range of 2026-12-25, the rights decision of 2026-12-26, and the retention of audit records of 2026-12-28), do the same for Anneal units. They restate a unit's predicates, and `verify.sh` has Lean check each restatement equal by `rfl` to the definition in the unit's own `Spec.lean`, compiled from the file Anneal proves the Rust against (`kernel-bridge-sync.py`'s byte comparison is only `make`'s fast pre-check). From those predicates they prove, conditionally: `I_V4`, `I_CS2`, `I_V3`, `I_V5`, `I_V2`, `I_L16`, `I_L14`, `I_L17`, `I_A2`, `I_K9`, `I_Acc2`, `I_Acc3`, `I_Acc4`, `I_Acc5`, `I_C2`, `I_C2b` (twice: the tenant-policy unit and the reclaim fence), `I_T1`, `I_K15`, `I_CC12`, `I_K10`, `I_K6`, `I_L5`, `I_X3` and `I_L3` whole (`I_L3` with pruning as a named hypothesis), `I_C2` a second time from the log unit, `I_CS1` given its POSIX conjunct, `I_N3` given its `transferable` conjunct, plus `I_A1`'s append-only conjunct and three of `I_L4`'s five. `specs/architecture/enforcement-map.md`'s lemma-obligations table records the hypotheses each bridge takes. All ten protocol modules are bridged, and four more were retired. (N) is derived from its lemmas symbolically. (P) is stated and not proved. See `specs/theorem.md` §8.

**Coverage, re-measured 2026-12-15 after Phase 23c.** `python3 verification/invariant-attribution.py --coverage` gives two figures:

- **165 of the 232 invariants are claimed** by a row of the tables below, and the attribution gate checks each claim.
- **189 of 232 are named** (2026-12-28) by some `.lean` file outside `verification/theorem/`. This figure counts docstring mentions too.

Lemma hypotheses in `verification/theorem/` are excluded by rule, because naming an ID there assumes the invariant.

Before the review the figures were 201 claimed and 202 of 211 named. The drop comes from two changes:

- the four retired modules;
- claims that no module theorem supports, which were dropped from the surviving rows.

Phase 23c then trimmed rows 9 and 11 to what their bridges support (160 → 156). `I-TQ` and `I-DI` now have no claim. Per-module verdicts are in `enforcement-parity.md` Phases 23b and 23c.

Read that number for exactly what it measures: an invariant is "named" when a `.lean` file references its ID. It is a *claim-attribution* figure, gated by `verification/invariant-attribution.py` (**186 claims supported, 0 unsupported, 0 allowlisted** across 38 rows). It is **not** an enforcement figure and not a per-invariant proof-depth figure: for the protocol modules the haystack is the module's own file, so those claims are self-witnessing. The bridges in `verification/theorem/` are what show a module's theorems support an abstract lemma. No protocol module is bound to production Rust. See [Claimed but not proven](#claimed-but-not-proven) for the IDs this file used to claim and no longer does. For the full architectural overview, spec-first methodology, memory/FFI contracts, and trust boundary documentation, see [`docs/architecture/formal-verification.md`](../docs/architecture/formal-verification.md).

---

## 1. In-Place Rust MIR Units (`verification/inplace_*/`)

All 28 in-place Anneal units (180 live production callable functions) pass standalone Lean 4 kernel replay (`[6/6]`) with **`0 sorry`**, **`taint_reasons: []`**, and only Lean's standard propositional extensionality axiom (`[propext]`).

> **Reachability caveat.** A receipt proves a theorem about a captured function
> body. It says nothing about whether production code ever *calls* that body, so
> the 163 figure is the size of the proven set, **not of the protected surface**.
>
> Of the 145 `pub fn` items across the 21 `*_kernel.rs` modules, **119 are
> referenced from workspace `src/`** and 26 have no caller anywhere
> (`python3 verification/kernel-coverage.py`, 2026-12-13). Those 26
> are tracked line-by-line in
> [`kernel-coverage-allow.txt`](kernel-coverage-allow.txt) and gated by
> [`kernel-coverage.py`](kernel-coverage.py) (`make kernel-coverage`, step
> `[5/5]` of `verify.sh`, and its own CI job), which fails on any *new* orphan
> and on any allowlist entry that has gone stale. The list is a burn-down: wire
> the function into its call path and delete its line, or drop the function and
> its spec.
>
> **Being referenced is still not being enforced.** The 2026-12-11 boundary
> audit found rules that pass that check while their *only* caller is itself a
> function nothing invokes — the proven rule sits behind a dead wrapper, so the
> shipped system does not apply it. Four such cases were shipping blockers. The
> same run reports **8** rules reachable only through a wrapper nothing calls
> and **29** reachable only from test code. `kernel-coverage.py --report` lists
> these depth-2 candidates; they are reported but deliberately **not** gated,
> because the regex call-graph is too coarse to block on (trait dispatch
> collapses by name, binaries are not modelled), so the list contains false
> positives and must be read by hand.
>
> Treat "163 verified functions" as a statement about proofs, and this section
> as the statement about coverage.

> **What the invariant column is, and is not.** The **Invariants & ADRs
> Verified** column lists only IDs that appear in the unit's `Spec.lean` or in
> its target production `.rs` — that is, IDs the proof or the kernel rustdoc
> actually names. `verification/invariant-attribution.py` (a `make check` gate)
> enforces exactly that correspondence. Rows were narrowed to it on 2026-12-13;
> IDs that earlier rows claimed and the units do not name are listed under
> [Claimed but not proven](#claimed-but-not-proven) below rather than deleted,
> because several are real intent against a future kernel.
>
> Two blind spots in that gate, so read them by hand: it parses only the
> **section 1** table (the protocol table in section 2 has three columns, so the
> gate reads an empty claim cell and checks nothing — section 2's claims were
> checked manually on 2026-12-13 and all 29 IDs appear in their modules), and
> its ID regex does not match the `I-FUSE-n` spelling, so row 24 is ungated.

| # | Unit Directory | Mode & Profile | Live Production Rust Target | Invariants & ADRs Verified | Verdict |
|---|----------------|----------------|-----------------------------|----------------------------|---------|
| 1 | `inplace_shard_inline_threshold/` | `selected_unit` (`UnitTheoremV2`) | `crates/kiseki-log/src/shard_inline_threshold.rs` (1 fn) | **`I-SF1`**, **`ADR-030 §3`**: `[floor, ceiling]` clamp envelope, exact interior `avail / proj` quotient, `proj = 0` safety | `selected_unit_verified` |
| 2 | `inplace_pool_capacity_thresholds/` | `selected_unit` (`UnitTheoremV2`) | `crates/kiseki-chunk/src/device.rs` (6 fns) | **`I-C5`**, **`I-D3`**, **`ADR-024`**, **`ADR-048`**: NVMe `(75,85,92,97)` & HDD `(85,92,97,99)`, 5-state `PoolHealth`, client vs internal write admission, SMART wear/sector evacuation | `selected_unit_verified` |
| 3 | `inplace_format_versioning/` | `selected_unit` (`UnitTheoremV2`) | `crates/kiseki-common/src/versioning.rs` (1 fn) | **`I-CP3`**, **`ADR-004`**: Rolling-upgrade wire-format compatibility (`Compatible`, `ForwardCompatible`, fail-closed `Incompatible`) | `selected_unit_verified` |
| 4 | `inplace_time_and_skew_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/time_kernel.rs` (6 fns) | **`I-T5`**, **`I-T6`**: Joint HLC strict lexicographic monotonicity & ceiling detection; overflow-free clock-skew classification & write refusal | `crate_verified` |
| 5 | `inplace_block_extent_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-block/src/extent_kernel.rs` (5 fns) | **`I-C7`**, **`ADR-029`**: Overflow-immune `Extent` bounds, saturating end, bidirectional adjacency, and interval-union merge | `crate_verified` |
| 6 | `inplace_log_shard_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-log/src/shard_kernel.rs` (12 fns) | **`I-O6`**, **`F-O6`**, **`I-V2`**, **`I-L3`**, **`I-L4`**, **`I-L16`**, **`I-A4`**, **`I-CS1`**, **`I-X3`**, **`I-V1`**, **`I-C2`**, **`ADR-033/034`**: 7-state `ShardState` write gate, busy mutex, multi-consumer + audit GC watermark floor, intent ack quorum (`min_acks` and a voter majority), prune boundary admitted per voter, chunk tombstone at refcount 0, split admitted only on a Healthy shard, a delta applied to a composition store only if it follows what the store holds, an intent incorporated once and in the order of its batch | `crate_verified` |
| 7 | `inplace_node_drain_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-control/src/node_drain_kernel.rs` (8 fns) | **`I-N1`..`I-N5`**, **`I-N7`**, **`I-L12`**, **`I-SF3`**, **`I-SF4`**, **`ADR-035`**: 5-state node lifecycle matrix, RF-floor drain gate, caught-up learner promotion, migration concurrency cap, the drain's voter-removal floor (`I-N3`) | `crate_verified` |
| 8 | `inplace_client_ffi_kernel/` | `selected_unit` (`UnitTheoremV2` FFI) | `crates/kiseki-client/src/ffi_kernel.rs` (3 `extern "C"` fns) | **`ADR-043`**: C-ABI non-null handle/pointer check, `(ptr, len)` slice guard, `u64` out-pointer read-after-write & universal `CallerMemory` disjointness frame law. The theorems cover the **three** kernel guards; all 8 `libkiseki_client` exports call them (`client/src/ffi.rs:152-153,199,228-231,276-279,312-314,338-339,368-369,400-401`), which is enforcement, not proof | `selected_unit_verified` |
| 9 | `inplace_block_alloc_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-block/src/block_alloc_kernel.rs` (6 fns) | **`I-C7`**, **`I-C8`**, **`ADR-029`**: Power-of-two block alignment, free-range bounds, split-remainder conservation, dual-superblock magic/version/generation check | `crate_verified` |
| 10 | `inplace_crush_placement_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-chunk/src/crush_placement_kernel.rs` (8 fns) | **`I-C3`**, **`I-C4`**, **`I-C6`**, **`I-D4`**, **`I-D5`**, **`I-L5`**, **`ADR-024`**, **`ADR-030`**: Distinct-device fragment placement, removed-device index lifting, 3-band inline/slab/direct routing, device lifecycle & safe removal, chunk write durability gate | `crate_verified` |
| 11 | `inplace_inline_budget_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/inline_budget_kernel.rs` (5 fns) | **`I-SF2`**, **`I-SF7`**, **`ADR-030`**: System-disk soft/hard metadata pressure clamp and Raft inline MiB/s throughput guard. The theorems are parametric in `floor`; the production call site passes `INLINE_FLOOR = 128 B` (`kiseki-control/src/threshold.rs:54,89`) | `crate_verified` |
| 12 | `inplace_shard_topology_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-control/src/shard_topology_kernel.rs` (6 fns) | **`I-L10`**, **`I-L11`**, **`I-L12`**, **`I-SF4`**, **`ADR-030`**, **`ADR-033`**: Initial shard formula `max(min(multiplier × N, shard_cap), shard_floor)` (ADR-033 §1; defaults `multiplier = 3`, `shard_cap = 64`, `shard_floor = 3` — `shard_topology.rs:38-42`), integer ratio floor, fewest-leaders / lowest-`NodeId` tie-break, `[start, end)` key routing with closed tail, `[2h, 24h]` default backoff clamp | `crate_verified` |
| 13 | `inplace_split_merge_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-log/src/split_merge_kernel.rs` (7 fns) | **`I-L6`**, **`I-L8`**, **`I-L11`**, **`I-L13`**, **`I-O2`**, **`I-O5`**, **`I-SF6`**, **`ADR-033`**, **`ADR-034`**: 3D shard ceiling split trigger, unpruned replay gate, cross-shard `EXDEV`, `< 25%`-on-every-dimension merge admission with post-merge ratio floor, HLC tie-break order. ADR-034's 24 h `merge_interval` is **not** a term in `can_merge_adjacent_shards` — the dwell is a caller obligation | `crate_verified` |
| 14 | `inplace_tenant_policy_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-control/src/tenant_policy_kernel.rs` (9 fns) | **`I-T1`**, **`I-T2`**, **`I-T4`**, **`I-Auth4`**, **`I-K5`**, **`I-K9`**, **`I-K14`**, **`I-K15`**, **`I-C2`**, **`I-C2b`**, **`I-CS2`**: 128-bit tenant isolation, `AccessRequest` lifecycle & expiry, hierarchical quota, compliance staleness floor & compression veto, `[5, 300]`s crypto-shred cache TTL window, retention-hold GC veto | `crate_verified` |
| 15 | `inplace_key_epoch_dedup_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs` (9 fns) | **`I-K5`**, **`I-K6`**, **`I-K10`**, **`I-K16`**, **`I-K17`**, **`I-K20`**, **`I-X2`**, **`ADR-011`**, **`ADR-028`**: Rotation epoch window, strictly monotonic rotation, atomic DEK re-wrap switch, crypto-shred compliance gate (ADR-010 §3–4: no retention tag, an active hold, or the audited override; fixed 2026-12-17, it had encoded the inverse), dedup policy admission, circuit breaker | `crate_verified` |
| 16 | `inplace_view_pin_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/view_pin_kernel.rs` (8 fns) | **`I-V3`** (the POSIX read floor `posix_read_floor_met`, 2026-12-22), **`I-V5`** (the same floor, for a read that presents a perspective sequence, 2026-12-23), **`I-V4`**, **`I-CS2`**, **`I-K9`**, **`I-L4`**, **`ADR-040`** (Phase 24 step 2 dropped the three earlier view claims, which the kernel does not support; see `theorem/BridgeViewPinKernel.lean`): Positive MVCC pin TTL clamp, expiry & sequence protection, bounded-staleness read window, monotonic view watermark & `Building -> Ready` transition | `crate_verified` |
| 17 | `inplace_audit_policy_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-audit/src/audit_policy_kernel.rs` (6 fns) | **`I-A1`**, **`I-A2`**, **`I-A4`**, **`I-A5`**, **`ADR-009`**, **`ADR-015`** (Phase 24 step 2 dropped the cluster-admin view claim, which the kernel does not support; see `theorem/BridgeAuditPolicyKernel.lean`): Strictly monotonic audit sequence, coherent tenant export filter, cluster-admin tenant anonymization, audit GC consumer watermark & safety-valve gap marker | `crate_verified` |
| 18 | `inplace_advisory_telemetry_budget_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-advisory/src/telemetry_budget_kernel.rs` (8 fns) | **`I-WA5`**, **`I-WA7`**, **`I-WA8`**, **`I-WA15`**, **`I-WA16`**, **`I-WA17`**, **`ADR-020/021`**: `k >= 5` anonymity floor (`MIN_K_ANONYMITY_FLOOR = 5`), covert-channel payload/delay bucketing, batched audit flush, hint payload & token-bucket rate caps | `crate_verified` |
| 19 | `inplace_advisory_workflow_policy_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/advisory_policy_kernel.rs` (9 fns) | **`I-WA1`**, **`I-WA3`**, **`I-WA6`**, **`I-WA7`**, **`I-WA9`**, **`I-WA10`**, **`I-WA12`..`I-WA15`**, **`I-WA18`**, **`I-WA19`**: Hierarchical (`Cluster >= Org >= Project >= Workload`) hint budgets, `Enabled/Draining/Disabled` opt-out lifecycle, strict monotonic phase ring, capability ceiling, uniform `SCOPE_NOT_FOUND` anti-oracle | `crate_verified` |
| 20 | `inplace_client_cache_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-client/src/client_cache_kernel.rs` (10 fns) | **`I-CC1`**, **`I-CC3`**, **`I-CC5`..`I-CC7`**, **`I-CC9`..`I-CC13`**, **`ADR-031`**: L1/L2 cache epoch & revocation check, parametric metadata-TTL freshness (`I-CC3` default **5 s**, `client/src/policy.rs:42`), parametric fabric-disconnect wipe trigger (`I-CC6` default **300 s**), crypto-shred cache wipe & detection-latency bound, `CacheMode` compliance override, staging caps (depth `<= 10`, files `<= 100 000`) | `crate_verified` |
| 21 | `inplace_spiffe_san_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/spiffe_san_kernel.rs` (9 fns) | **`I-Auth3`**, **`I-NG1`**, **`I-NG5`**, **`I-NG17`**, **`I-NG21`**: RFC 3986 percent-decode normalization, control/slash/NUL smuggling rejection, unique tenant SAN rule (`count = 1`), non-empty `[1, 64]`-byte idempotency key (`MAX_IDEMPOTENCY_KEY_BYTES = 64`, `spiffe_san_kernel.rs:17`) | `crate_verified` |
| 22 | `inplace_pnfs_security_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-gateway/src/pnfs_security_kernel.rs` (8 fns) | **`I-PN1`**, **`I-PN4`**, **`I-PN6`**, **`I-PN7`**, **`I-PN8`**, **`ADR-038`**, **`ADR-039`**: Dual-opt-in NFS plaintext gate + single-tenant cap + halved 60 s TTL (`PLAINTEXT_HALVED_LAYOUT_TTL_SECS`), **11**-opcode RFC 8881/8435 DS allowlist, `fh4` admissibility (whole-segment: `!revoked ∧ mac_matches ∧ expiry > now ∧ stripe_index = 0`; legacy per-stripe, Phase 19b: `!revoked ∧ mac_matches ∧ expiry > now`), active-node layout eligibility, full-segment MDS cache-hit coverage. `mac_matches` is an *input*: the constant-time compare itself lives at `gateway/src/pnfs.rs:213-223` and is outside the proof | `crate_verified` |
| 23 | `inplace_native_gateway_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-proto/src/native_gateway_kernel.rs` (11 fns) | **`I-NG6c`**, **`I-NG9`**, **`I-NG11`**, **`I-NG12`**, **`I-NG14`**, **`I-NG18`**, **`I-NG19`**, **`I-NG22`**, **`I-NG24`**, **`I-NG26`**, **`I-NG28`**, **`ADR-042`**: Trusted-compute dual opt-in, unary / streaming / 64 MiB-multipart write tiering, pre-allocation stream cap, fencing token validated strictly *before* idempotency dedup (`I-NG18`), drain-quiesce lease TTL gate, `workflow_ref` write policy, single-`first`-frame stream automaton, never-reused monotonic inode plus its exhaustion guard `inode_successor_exists` (Phase 19a), `NodeBindings` drain-state table, CXI 4-gate pre-decode DoS limiter | `crate_verified` |
| 24 | `inplace_fuse_safety_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-fuse/src/fuse_safety_kernel.rs` (9 fns) | **`I-FUSE-1`..`I-FUSE-4`**, **`I-FUSE-7`**, **`I-FUSE-8`**, **`ADR-043`**: Exactly-once `ReplySlot` finalization & `EIO` drop fallback, panic/cancel isolation & guaranteed `in_flight` slot release, `ZeroOnCancel` drop zeroization, non-blocking `EAGAIN` backpressure, watchdog recovery | `crate_verified` |
| 25 | `inplace_reclaim_fence_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-chunk/src/reclaim_fence_kernel.rs` (1 fn) | **`I-C2b`**, **`ADR-051`**: Node reclaim fence (Alternative C): no physical reclaim while any retention hold is in the replicated state or the node is behind its leader | `crate_verified` |
| 26 | `inplace_shard_range_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/shard_range_kernel.rs` (2 fns) | **`I-L14`**, **`I-L17`**, **`ADR-033`**, **`ADR-034`**: The order of two 256-bit keys, word by word, and whether a key is in a shard's range (`[start, end)`, without an end for the last range). The router, the log's range check and the cut of a split or merge all use it | `crate_verified` |
| 27 | `inplace_rights_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/rights_kernel.rs` (4 fns) | **`I-Acc2`**, **`I-Acc3`**, **`I-Acc4`**, **`I-Acc5`**, **`ADR-059`**: Whether an entry of a rights list counts for a request, what a list and a policy say, and whether a needed right is there. A policy never gives a right, the right by office is not taken away, and what denies counts for a request without an identity. `kiseki_common::rights` folds them over lists, and the gateway's judge asks it for every read, change and refusal (that it asks, tests show and not the unit) | `crate_verified` |
| 28 | `inplace_audit_retention_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-audit/src/audit_retention_kernel.rs` (3 fns) | **`I-A8`**, **`ADR-009`**: When a record leaves the audit log: whether a horizon may move, whether a retention has ended, and that nothing leaves under a hold or unconfirmed. `Ledger::remove` asks it for each command of the audit group | `crate_verified` |

### Claimed but not proven

Until 2026-12-13 the table above claimed **54 invariant IDs** that appear in
neither the unit's `Spec.lean` nor its target `.rs`. They are recorded here
rather than silently dropped, because the reason differs per ID and the repair
differs with it. Nothing below is proven today; treat every line as **intent**.
Each was checked against `specs/invariants.md`, the unit's `Spec.lean`,
`Proof.lean`, `request.json`, and the target `.rs` on 2026-12-13.

**Not expressible as a scalar MIR predicate** — the invariant is a whole-system
or structural property, so narrowing the row is the correct repair and the ID
should never return to it:

| Row | Dropped | Why |
|---|---|---|
| Row 15 | `I-K1`, `I-K2`, `I-K3`, `I-K4`, `I-K7`, `I-K8` | "no plaintext chunk ever persisted", "no plaintext on the wire", envelope layering, ciphertext-without-plaintext access, AEAD-everywhere, keys-never-logged. None is a scalar function of scalar arguments. |
| Row 15 | `I-K11`, `I-K12` | Tenant-KMS-loss responsibility and key-manager availability — operational contracts, not code predicates. |
| Row 14 | `I-T3`, `I-T4c` | Cross-tenant key inaccessibility; audit-logging of cluster-admin pool changes. |
| Row 17 | `I-A6` | `SetTuningParams` audit recording — an emit-site obligation, not a decision function. |
| Row 7 | `I-N6` | Node-transition audit recording. The unit proves the transition *matrix*; it does not prove anything is written to the audit shard. |
| Row 11 | `I-L7`, `I-L9` | Delta-envelope header/payload separation; inline-payload immutability. |
| Row 10 | `I-D1` | Automatic EC/replica repair on device failure. |
| Row 20 | `I-CC2`, `I-CC8` | Zeroize-before-deallocate; cache ephemerality / orphan-pool adoption. |
| Row 19 | `I-WA2` | Advisory-subsystem isolation from the data path. |
| Row 22 | `I-PN2`, `I-PN3` | DS statelessness; DS plaintext boundary. |
| Row 24 | `I-FUSE-5`, `I-FUSE-6` | Dedicated `kiseki-fuse-session` thread; `Send + Sync + 'static` bound. Both are type- and thread-level facts. |

**Proven elsewhere in this suite** — the ID is real and covered, by a different
unit or by a section-2 protocol module, so only the row was wrong:

| Row | Dropped | Actually proven in |
|---|---|---|
| Row 13 | `I-O1` | `protocols/TopologyDrainAndMerge.lean` |
| Row 10 | `I-D3` | Row 2 (`inplace_pool_capacity_thresholds`, `chunk/src/device.rs`) |
| Row 23 | `I-NG2`, `I-NG16` | `protocols/DecoupledAckRaft.lean` |
| Row 22 | `I-PN5` | `protocols/TopologyDrainAndMerge.lean` |

**Genuine coverage gaps** — plausible future kernel work, no proof today:
row 4 `I-T7` (Raft-sequence vs HLC ordering layering; the unit proves HLC
monotonicity, not the layering), row 14 `I-X1` and `I-O3`, row 15 `I-CP2`
(single hydrator per node), row 16 `I-CS3` (cross-site eventual consistency),
row 20 `I-O4` (control-plane-free discovery), row 21 `I-Auth2`, `I-Auth4` and
`I-K13`, row 21 `I-NG4` (cross-shard rename `EXDEV`; the related `I-L8` is
proven in row 13, but no unit proves `I-NG4` itself), row 19 `I-WA4` and
`I-WA11`, row 23 `I-NG1`, `I-NG3`, `I-NG5`,
`I-NG7`, `I-NG8`, `I-NG10`, `I-NG13`, `I-NG15`, `I-NG17`. (Row 21 *does* prove
`I-NG1`, `I-NG5` and `I-NG17` for the SAN/idempotency-key surface; row 23's
claim to them was about the proto-handler surface, which is unproven.)

**IDs that do not exist.** Four of the dropped claims named invariants that
`specs/invariants.md` does not define at all:

* **`I-B1`..`I-B4`** (rows 8 and 21). Searched `specs/`, `docs/` and `crates/`
  with `grep -rnoE '\bI-B[0-9]{1,2}[a-z]?\b'` and a whole-repo pass over
  `*.md *.rs *.lean *.py *.txt *.feature *.json`: the only hits are *consumers*
  — this file, `invariant-attribution-allow.txt`,
  `docs/architecture/formal-verification.md`, `docs/security/model.md`,
  `specs/architecture/enforcement-map.md:431` and
  `specs/escalations/2026-12-11-proven-rules-not-enforced.md`. There is no
  boundary/FFI invariant family in `specs/invariants.md` (its 26 `##` sections
  are listed there); `I-B1`..`I-B4` are a shorthand four documents share and no
  spec defines. Either add the family to `specs/invariants.md` or stop citing it.
* **`I-C9`** (row 10). The Chunk family is `I-C1`..`I-C8` plus `I-C2b`.
* **`I-CC4`** (row 20, via the `I-CC1`..`I-CC12` range). The Client Cache family
  skips 4: it is `I-CC1`..`I-CC3`, `I-CC5`..`I-CC13`.
* **`I-NG6`** (row 23, via the `I-NG1`..`I-NG17` range). The ID is split:
  `I-NG6a`, `I-NG6b`, `I-NG6c`. Only `I-NG6c` is proven.
Separately, `I-FUSE-3.1` appears in `fuse_safety_kernel.rs:2,17,61` and in unit
24's `Spec.lean`, but not in `specs/invariants.md`. It is a kernel-local
refinement of `I-FUSE-3`, not a spec ID — row 24 cites `I-FUSE-3` for it.

**Family coverage is unaffected.** Each of the 19 families in
`specs/architecture/enforcement-map.md:412-431` still has at least one ID named
by a `Spec.lean` or kernel `.rs`, so `CLAUDE.md`'s "covering all 19 invariant
families" survives the narrowing. The one sub-range with zero support is
`I-B1`..`I-B4` inside family 19 ("Cross-Cutting, FFI & FUSE"); that family is
carried by `I-CP1`, `I-CP3`, `I-CP4`, `I-CP5`, `I-CP5b`, `I-CP6` and
`I-FUSE-1`..`I-FUSE-4`, `I-FUSE-7`, `I-FUSE-8`.

> **Narrowing these rows makes the allowlist stale on purpose.**
> `invariant-attribution-allow.txt` is shrink-only, and `make check` fails on an
> entry that is no longer unsupported. Re-baseline with
> `python3 verification/invariant-attribution.py --update-allow` and check the
> diff only ever removes lines.

---

## 2. Distributed Protocol & Crash-Recovery Proofs (`verification/protocols/`)

Multi-node Raft message interleavings, out-of-order RPC arrivals, and mid-flush power failures are modeled and proved as mechanized Lean 4.35.0 state machines (`0 sorryAx`, constructive `[propext, Quot.sound]` axioms, replayed by `nanoda_bin`):

| # | Lean 4 Module | Invariants & ADRs Verified | Key Mechanized Theorems |
|---|---------------|----------------------------|-------------------------|
| 1 | `protocols/DecoupledAckRaft.lean` | **`I-L1`**, **`I-L2`**, **`I-L3`**, **`I-L5`**, **`I-CS1`**, **`I-NG2`**, **`I-NG16`**, **`ADR-047`** | `quorum_intersection_nonempty`, `acked_write_survives_in_every_recovery_quorum`, `committed_log_entry_immutable`, `step_preserves_invariant` (all-or-nothing multi-chunk visibility), `posix_sync_commit_immediately_visible`, `replica_logs_prefix_comparable` (`I-L1` over per-replica committed logs), `acked_intent_held_by_live_replica` and `intent_kept_or_logged` (`I-L2`: an intent acked on a quorum survives every crash `F2` allows; an ack below quorum is the counter-model) |
| 2 | `protocols/ChunkRefcountConvergence.lean` | **`I-C2`**, GH `#241` | `applyTrace_preserves_digest`, `refcount_converges_order_independently` (`pending_decrements` drains to `0` and `liveRefcount = adds - decs` under arbitrary arrival order), `early_decrement_commutes_with_create`, `gc_eligible_iff_zero_net_refs_and_no_holds` |
| 4 | `protocols/HydratorCompactionGap.lean` | **`I-CP1`**, **`I-CP5`**, **`I-CP5b`**, **`I-CP6`**, **`I-V2`**, **`I-X3`**, **`ADR-040`** | `empty_read_deltas_never_false_halts` (`I-CP5b`), `positive_gap_evidence_halts` (`I-CP5`), `batch_commit_preserves_replay_prefix`, `halt_noninterference_across_shards` (`I-CP4`), `transient_error_alarms_and_never_advances` (`I-CP6`, as amended by G35c), `base_install_clears_halt` (ADR-040 §D6.2, C5), `base_install_never_regresses` |
| 5 | `protocols/TopologyDrainAndMerge.lean` | **`I-N3`**, **`I-SF3`**, **`I-O1`**, **`I-PN5`**, **`I-PN9`** | `stepMigration_preserves_rf_floor`, `eviction_implies_all_shards_replaced_and_at_rf`, `split_range_exact_partition`, `mergeDeltasByHlc_preserves_sorted`, `inline_redb_gc_preserves_all_live_deltas`, `topology_event_or_lag_always_evicts_affected_layout` |
| 7 | `protocols/SlabCompactorTiering.lean` | **`I-SE1`**, **`I-SE3`**, **`I-SE4`**, **`I-SE6`**, **`ADR-048`** | `cold_flip_implies_slab_durable` (`I-SE1`), `cold_flip_implies_hot_durable` (`I-SE2`, preserves `I-CS1`), `evict_implies_cold_and_durable` (`I-SE4`), `slab_deletable_head_unreferenced` (`I-SE3`) |
| 9 | `protocols/KeyEnvelopeSeparation.lean` | **`I-K1`**, **`I-K2`**, **`I-K4`**, **`I-K7`**, **`I-K8`**, **`I-K19`**, **`I-L7`**, **`I-T3`** | `plaintext_never_persists` + `persisted_is_sealed_and_authenticated` (`I-K1`/`I-K7`), `internal_wire_never_carries_plaintext` (`I-K2`, over the `isInternal` predicate) with `client_edge_carries_plaintext_by_design` recording the `I-PN3` exemption, `splice_into_other_envelope_fails` (`I-K17` AAD binding), `compaction_carries_payload_opaquely` (`I-L7`), `enforcement_is_payload_independent` (`I-K4`), `tenant_cannot_read_other_tenant_keys` (`I-T3`/`I-K19`), `emitted_log_has_no_key_material` (`I-K8`, over list membership), `release_zeroizes` (`I-CC2`), `composition_has_exactly_one_tenant` (`I-X1`) |
| 10 | `protocols/NativeGatewaySemantics.lean` | **`I-NG3`**, **`I-NG4`**, **`I-NG7`**, **`I-NG8`**, **`I-NG15`**, **`I-NG20`**, **`I-NG23`**, **`I-NG25`**, **`I-NG29`**, **`I-Auth5`**, **`ADR-042`** | `unfsynced_write_not_visible` + `follower_behind_own_fsync_routes_to_leader` (`I-NG3`), `cross_shard_rename_is_exdev` (`I-NG4`), `posix_handle_pinned_to_open_time_mode` (`I-NG6b`), `object_read_independent_of_later_flip` (`I-NG6a`), `both_redirects_forward_the_append` (`I-NG8`), `every_topology_event_strictly_increases_version` (`I-NG13`), `handle_token_invalid_as_dek_ticket` (`I-NG15` key-domain separation), `topology_leaks_no_foreign_shard` (`I-NG20`, over list membership), `concurrent_acquire_is_rejected` (`I-NG10`), `no_app_data_without_attestation_first` (`I-NG25` — a trace property; `closed` absorption is what a per-frame check cannot give), `plaintext_never_on_unencrypted_binding` (`I-NG29`; a naive selector is the counter-model), `admitted_request_has_exactly_one_tenant` (`I-Auth5`; ambiguous and unknown credentials are refused) |
| 11 | `protocols/AdvisoryIsolation.lean` | **`I-WA2`**, **`I-WA11`** | `advisory_failure_never_blocks` / `never_delays` / `never_reorders` (`I-WA2`, each stated as independence across two arbitrary health states), `workflow_has_exactly_one_workload` + `invalid_cert_denies_every_operation` (`I-WA3`, over the whole op type — stream TLS is necessary, not sufficient), `reregistration_is_rejected` (`I-WA4`), `hint_overridden_on_retention_hold` (`I-WA9`), `admitted_request_has_only_admissible_fields` (`I-WA11`, over list membership) |
| 12 | `protocols/BootOrderAndPlacement.lean` | **`I-CP-Move`**, **`ADR-049`**, **`ADR-030`** | `freshness_bound_is_refresh_plus_tolerance` (`I-DI1`, 60 s + 30 s), `boot_opening_catalog_store_first_is_rejected` (`I-DI3`, a trace property) + `raft_log_is_exempt_from_boot_order` (ADR-049 §D9), `strict_without_matching_device_fails_to_start` (`I-DI5`), `distinct_derivations_stay_distinguishable` (`I-DI13`), `cannot_move_while_prior_path_nonempty` (`I-CP-Move`), `no_metadata_device_raises_persistent_error` + `over_hard_limit_refuses_inline_writes` (`I-SF8`) |
| 13 | `protocols/CompositionOverlayAndCache.lean` | **`I-CP9`**, **`I-CC8`**, **`I-L9`**, **`I-PN2`**, **`ADR-040`** | `read_after_write_sees_the_write` (`I-CP9` — the read-after-write race the overlay ordering exists to prevent), `double_spawn_for_same_shard_refused` + `distinct_shard_registers_successfully` (`I-CP2`, the per-shard not per-node correction), `scrub_wipes_every_orphan` (`I-CC8`), `threshold_changes_apply_prospectively_only` (`I-L9`), `writable_shared_mmap_is_enotsup` (`I-O8`), `ds_crash_recovery_is_a_noop` (`I-PN2`) |

> **No protocol module is bound to production Rust.** Each proves rules
> as *specified*, so all of them are Specified-and-Proven and never Enforced.
>
> Since Phase 23c every surviving module has a bridge in
> `verification/theorem/`. A bridge proves an abstract lemma, or a named
> conjunct of one, from the module's own theorems. The claims column
> above lists only IDs a bridge supports, plus P and C IDs a module states
> and no bridge can support while (P) is unproved.
>
> Rows 9 and 11 were trimmed on 2026-12-15:
>
> - Row 9 dropped `I-K3` (the bridge assumes it), `I-K17` and `I-CC2`
>   (no bridge uses those theorems), `I-X1`, and `ADR-002`. ADR-002 is
>   under escalation:
>   `specs/escalations/2026-12-15-tenant-kek-wraps-no-secret.md`.
> - Row 11 dropped `I-WA3`, `I-WA4` and `I-WA9`. The security layer has
>   no authorization, registration or placement for them to land on.
>
> Several bridges are conditional, and each states its hypotheses in its
> own file:
>
> - `ChunkRefcountConvergence` (`Coupled`);
> - `BootOrderAndPlacement` (disk facts);
> - `TopologyDrainAndMerge` (crash-free traces).

### Invariants deliberately not mechanized

The nine below are **not** an accidental remainder — each was examined and
judged to have no state machine to prove. Recorded so the gap is a decision
with a reason rather than a silent omission.

| ID | Why no Lean theorem |
|---|---|
| `I-Auth2` | States that a second-stage auth is *optional*. An optionality statement has no behaviour to constrain. |
| `I-FUSE-5` | A runtime thread-placement and naming requirement (`std::thread` named `kiseki-fuse-session`, not `spawn_blocking`). Observable only by inspecting a running process; belongs to a test, not a model. |
| `I-FUSE-6` | A Rust trait-bound property (`Send + Sync + 'static`). The Rust compiler already proves it; a Lean restatement would assert it, not check it. |
| `I-K11` | Explicitly a documentation claim — Kiseki "provides no system-side escrow". The content is the *absence* of a feature; there is nothing to verify. |
| `I-K13` | A PKI configuration statement (per-tenant certs signed by the Cluster CA). Deployment topology, not an algorithm. |
| `I-NG27` | An architectural layering statement (service contract split from transport binding). A claim about code organisation. |
| `I-O3` | A trust-domain classification. Assigns a component to a domain; asserts no transition. |
| `I-O4` | The invariant itself records the mechanism as "deferred to architect". There is no specified mechanism to model. |
| `I-O7` | OS-level runtime integrity monitoring (ptrace, `/proc/pid/mem`, debugger attach, core dumps). Outside any model of Kiseki's own state. |

Four of these (`I-FUSE-5`, `I-FUSE-6`, `I-K13`, `I-O7`) would be better served
by a falsifiable test than by a proof, and `I-O4` cannot be served by either
until its mechanism is specified. Together with the one unclaimed G34 invariant (named only as a lemma
hypothesis), `I-K21` (Phase 23e), named only as a lemma hypothesis, and the 50 claims the bridge reviews dropped and no later module restored,
they are the 67 unclaimed IDs. Do not read the 67 as "proofs outstanding".

---

## Directory Layout

```text
verification/
├── README.md                                      # Suite overview & quickstart (zero .rs duplication)
├── batch.json                                     # Anneal batch manifest (schema_version 1, all 24 MIR units)
├── verify.sh                                      # End-to-end gate: [1/5] zero-dup, [2/5] Anneal batch, [3/5] receipt audit, [4/5] protocols + kernel replay, [5/5] kernel reachability
├── kernel-coverage.py                             # Gate [5/5]: every verified kernel fn must have a production caller
├── kernel-coverage-allow.txt                      # Burn-down list of verified-but-unreachable kernel fns (26)
├── invariant-attribution.py                       # `make check` gate: every invariant ID a row claims is in that unit's Spec.lean or target .rs
├── invariant-attribution-allow.txt                # Shrink-only baseline of unsupported claims (re-baseline after narrowing a row)
├── unit-source-integrity.py                       # `make check` gate: each unit still compiles standalone & matches its receipt's source digests
├── unbound-steps.py                               # `make check` gate: no new BDD step definition is unreachable from every scenario
├── unbound-steps-ceiling.txt                      # Shrink-only ceiling for the above
├── self-witnessing-steps.py                       # `make check` gate: no BDD Then step asserts on state it wrote itself
├── self-witnessing-inert-baseline.txt             # Baseline for the above
├── inplace_shard_inline_threshold/                # Unit 1:  crates/kiseki-log/src/shard_inline_threshold.rs
├── inplace_pool_capacity_thresholds/              # Unit 2:  crates/kiseki-chunk/src/device.rs
├── inplace_format_versioning/                     # Unit 3:  crates/kiseki-common/src/versioning.rs
├── inplace_time_and_skew_kernel/                  # Unit 4:  crates/kiseki-common/src/time_kernel.rs
├── inplace_block_extent_kernel/                   # Unit 5:  crates/kiseki-block/src/extent_kernel.rs
├── inplace_log_shard_kernel/                      # Unit 6:  crates/kiseki-log/src/shard_kernel.rs
├── inplace_node_drain_kernel/                     # Unit 7:  crates/kiseki-control/src/node_drain_kernel.rs
├── inplace_client_ffi_kernel/                     # Unit 8:  crates/kiseki-client/src/ffi_kernel.rs
├── inplace_block_alloc_kernel/                    # Unit 9:  crates/kiseki-block/src/block_alloc_kernel.rs
├── inplace_crush_placement_kernel/                # Unit 10: crates/kiseki-chunk/src/crush_placement_kernel.rs
├── inplace_inline_budget_kernel/                  # Unit 11: crates/kiseki-common/src/inline_budget_kernel.rs
├── inplace_shard_topology_kernel/                 # Unit 12: crates/kiseki-control/src/shard_topology_kernel.rs
├── inplace_split_merge_kernel/                    # Unit 13: crates/kiseki-log/src/split_merge_kernel.rs
├── inplace_tenant_policy_kernel/                  # Unit 14: crates/kiseki-control/src/tenant_policy_kernel.rs
├── inplace_key_epoch_dedup_kernel/                # Unit 15: crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs
├── inplace_view_pin_kernel/                       # Unit 16: crates/kiseki-common/src/view_pin_kernel.rs
├── inplace_audit_policy_kernel/                   # Unit 17: crates/kiseki-audit/src/audit_policy_kernel.rs
├── inplace_advisory_telemetry_budget_kernel/      # Unit 18: crates/kiseki-advisory/src/telemetry_budget_kernel.rs
├── inplace_advisory_workflow_policy_kernel/       # Unit 19: crates/kiseki-common/src/advisory_policy_kernel.rs
├── inplace_client_cache_kernel/                   # Unit 20: crates/kiseki-client/src/client_cache_kernel.rs
├── inplace_spiffe_san_kernel/                     # Unit 21: crates/kiseki-common/src/spiffe_san_kernel.rs
├── inplace_pnfs_security_kernel/                  # Unit 22: crates/kiseki-gateway/src/pnfs_security_kernel.rs
├── inplace_native_gateway_kernel/                 # Unit 23: crates/kiseki-proto/src/native_gateway_kernel.rs
├── inplace_fuse_safety_kernel/                    # Unit 24: crates/kiseki-fuse/src/fuse_safety_kernel.rs
├── inplace_reclaim_fence_kernel/                  # Unit 25: crates/kiseki-chunk/src/reclaim_fence_kernel.rs
├── inplace_shard_range_kernel/                    # Unit 26: crates/kiseki-common/src/shard_range_kernel.rs
├── inplace_rights_kernel/                         # Unit 27: crates/kiseki-common/src/rights_kernel.rs
├── inplace_audit_retention_kernel/                # Unit 28: crates/kiseki-audit/src/audit_retention_kernel.rs
├── protocols/                                     # Mechanized Lean 4.35.0 distributed protocol & crash proofs
│   ├── lean-toolchain                             # Pinned leanprover/lean4:v4.35.0
│   ├── DecoupledAckRaft.lean                      # Quorum intersection, ADR-047 durability, I-L1/I-L2/I-L3/I-L5/I-NG16
│   ├── ChunkRefcountConvergence.lean              # Out-of-order refcount parking & GC convergence (I-C1/I-C2/I-C2b)
│   ├── HydratorCompactionGap.lean                 # Atomic hydrator progression & no-false-halt (I-CP1..6, ADR-040)
│   ├── TopologyDrainAndMerge.lean                 # Voter drain RF floor, split partition, HLC merge, bus lag (I-N3/5, I-L14/15, I-PN5/9)
│   ├── SlabCompactorTiering.lean                  # Durability-ordered hot/cold flips & whole-slab deletion (I-SE1..6, ADR-048) [spec-only]
│   ├── KeyEnvelopeSeparation.lean                 # No plaintext at rest/on internal wire, AEAD-only, AAD splice resistance, key-group isolation (I-K1/2/3/4/7/8/17/19, I-L7, I-T3, I-CC2, I-X1) [spec-only]
│   ├── NativeGatewaySemantics.lean                # fsync visibility, rename, crypto-flip scope, lease fencing, topology version, cxi attestation order, RDMA binding selection, client-edge tenant attribution (I-NG3/4/6a/6b/7/8/10/13/15/20/23/25/29, I-Auth5) [spec-only]
│   ├── AdvisoryIsolation.lean                     # Advisory/data-path isolation, per-op authz, client-id pinning, field vocabulary (I-WA2/3/4/9/11) [spec-only]
│   ├── BootOrderAndPlacement.lean                 # Inventory freshness, no-fjall-before-policy, Strict start failure, path-move safety (I-DI1/3/5/13, I-CP-Move, I-SF8) [spec-only]
│   ├── CompositionOverlayAndCache.lean            # Write-behind overlay ordering, hydrator-per-shard gate, cache ephemerality, mmap surface (I-CP2/9, I-CC8, I-L9, I-O8, I-PN2) [spec-only]
│   └── AllProtocols.lean                          # Umbrella entrypoint & #print axioms audit
└── receipts/                                      # Machine-verifiable Anneal Receipt v3 JSON artifacts (24 files)
```

`verify.sh` runs five steps, the last of which is `kernel-coverage.py`. The
other four Python gates — `invariant-attribution.py`,
`unit-source-integrity.py`, `unbound-steps.py`, `self-witnessing-steps.py` —
are **not** part of `verify.sh`; they run from `make check` (`Makefile:303`)
and from their own jobs in `.github/workflows/formal-verification.yml`. A green
`make verify-lean` therefore says nothing about whether the claims in this file
are honest; `make invariant-attribution` is what says that.

---

## Reproducing Verification Locally

### Prerequisites

1. Linux x86_64 with `bwrap` (`bubblewrap`) and `python3` installed for Anneal's ExecSeal Tier 1 sandbox and receipt/axiom auditing.
2. Install `cargo-anneal` (`v0.2.0-alpha.17`) and provision its pinned `rustc` + Lean 4.35.0 toolchain (including `leanexport` and `nanoda_bin`):
   ```bash
   cargo install --locked cargo-anneal@0.2.0-alpha.17
   cargo anneal setup
   ```

### Run the Full Suite (24 MIR Units + Receipt Audit + 14 Protocol Proofs)

```bash
make verify-lean
# or directly:
./verification/verify.sh
```

### Run Only the Distributed Protocol Proofs (~1 second)

```bash
./verification/verify.sh --protocols-only
```

### Run a Single Anneal MIR Unit

```bash
cargo anneal verify \
  --request verification/inplace_fuse_safety_kernel/request.json \
  --receipt-out verification/receipts/inplace_fuse_safety_kernel.receipt.json
```
