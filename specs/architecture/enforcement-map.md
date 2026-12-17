# Enforcement Map — Invariant → *Intended* Enforcement Point

> ## READ THIS FIRST — what this document is, and is not
>
> This is a **design document**: it records where each invariant is *intended*
> to be enforced. It is **not** a report of what the shipped system currently
> enforces, and most rows have never been verified against the code.
>
> **A row in this table is not evidence of enforcement.** The default status of
> every row is **UNVERIFIED**. Only the rows listed under
> [Verified enforcement status](#verified-enforcement-status-2026-12-11) below
> have been checked against the implementation.
>
> **Why this warning exists.** A 2026-12-11 boundary audit found that this file
> asserted enforcement for roughly 26 rows whose enforcement point does not
> exist — including 11 rows citing a `control/pkg/...` Go tree that was never
> written, and ~15 naming symbols with zero occurrences in the repository. Of
> 40 rows read in depth, 19 were not enforced. Because the formal verification
> suite was simultaneously green (24/24 units, 0 sorry, untainted), the
> combination read as "proven and enforced" when several rules had no caller at
> all. Four were shipping blockers.
>
> **The three states are distinct and must not be conflated:**
>
> | | meaning |
> |---|---|
> | **Specified** | the rule is written down in `specs/invariants.md` |
> | **Proven** | a Lean/Anneal proof shows a function satisfies the rule |
> | **Enforced** | the shipped execution path actually applies the rule |
>
> A proof establishes *Proven*. It says nothing about *Enforced* — a verified
> function with no caller protects code that never runs. See
> `specs/escalations/2026-12-11-proven-rules-not-enforced.md`.
>
> ### The two added columns (2026-12-12)
>
> Every per-family table now carries `Proven` and `Enforced` so the three states
> can no longer collapse into one. Both are **evidence-backed or `—`**; neither
> is ever inferred from the Mechanism prose.
>
> - **`Proven`** names the specific verified function(s) whose own rustdoc cites
>   this invariant ID. Derived mechanically from the `///` block immediately
>   above each `pub fn` in `crates/*/src/*_kernel.rs`. **Module-level `//!`
>   headers are deliberately ignored** — they list every ID a file touches, and
>   crediting a row from those is exactly the misattribution that put
>   `I-NG1..I-NG17` in `verification/README.md` against a kernel covering only
>   the non-contiguous `{NG6c,9,11,12,14,18,19,22,24,26,28}`.
>   **73 of 117 rows** name a proven function.
> - **`Enforced`** is populated *only* from the verified-status table below —
>   **12 of 117 rows**. `—` means never checked, not "fine".
>
> A row reading `` `some_kernel::some_fn` `` in Proven and `—` in Enforced is
> the characteristic shape of this whole problem: a proof exists, and nobody has
> established that anything calls it.

**Status**: Design intent. Enforcement status per row is UNVERIFIED unless
listed in the verified-status section below.
**Originally written**: 2026-04-25 (architect phase — "enforcement code still
absent; implementer to wire").
**Audited**: 2026-12-11 (partial — 40 of 137 rows read in depth).
**Restructured**: 2026-12-12 (Proven/Enforced split — Phase 18b of
`specs/implementation/enforcement-parity.md`).

Every invariant from specs/invariants.md mapped to WHERE in the
architecture it is intended to be enforced. Invariant without enforcement =
violation — so an unverified row is an open question, not a reassurance.

## Safety lemma obligations (Phase 24, machine-checked)

This section is the exception to the banner above. It is not design intent:
each row records the **evidence** that the shipped code meets one of the 45
safety lemmas `specs/theorem.md` derives (T)–(A) from.
`verification/lemma-obligations.py` (part of `make verify`) checks that:

- every lemma has exactly one row;
- every cited file, symbol, unit, bridge and mutant exists;
- no verdict is above the evidence on its line.

Scenario tags are computed from `@lemma:<ID>` tags in `specs/features/`,
not typed here.

**Verdicts**, lowest first:

- `UNCHECKED`: nothing examined yet.
- `UNBUILT`: no enforcement point exists; the notes name an issue.
- `PROVEN-ONLY`: a kernel is verified, but the decision on the shipped
  path is not shown to be its.
- `WIRED`: the enforcement point decides, with caller evidence cited.
- `ENFORCED`: as WIRED, plus a runnable tagged scenario and a killed
  mutant.

An Anneal unit in the unit column is a *claim* the attribution gate checks.
It is not a bridge from the unit's spec to the lemma (step 2), and it is not
evidence that the kernel decides on the shipped path (step 3).

<!-- lemma-obligations:begin -->
| lemma | clause | enforcement point | Anneal unit | kernel ⇒ lemma bridge | caller evidence | mutant | verdict | notes |
|---|---|---|---|---|---|---|---|---|
| `I-X3` | T | `crates/kiseki-log/src/raft_shard_store.rs::watermark_advance_decision`; `crates/kiseki-log/src/shard_kernel.rs::watermark_admits` | `inplace_log_shard_kernel` | `Kiseki.Theorem.BridgeLogShardKernel.bridge_I_X3` | the supervisor runs the watermark round (`crates/kiseki-log/src/raft_shard_store.rs:1479`), proposes `AdvanceWatermark`, and the state machine prunes on apply (`crates/kiseki-log/src/raft/state_machine.rs:1109`) | killed (2026-12-17) | ENFORCED | Step 3 (2026-12-15): the hydrator watermark round proposes a prune only when every voter has reported (`watermark_advance_decision`); the state machine prunes on `AdvanceWatermark` apply. No kernel. Not checked: whether the abstraction of the composition store excludes overlay rows. Step 4 (2026-12-15): `multi-node-raft.feature` "Pruning never passes a lagging replica's composition store" (`@lemma:I-X3`, own cluster with a 500 ms watermark round) holds one follower's hydrator (test-only `POST /admin/test/hydrator/pause/1` (and `/0`), which keeps reporting the lagging position), writes 5 objects, resumes it, and requires the follower to serve them all with no stalled hydrator. `verification/mutants/I-X3.patch` prunes to the most advanced voter instead of the least: killed, the follower answered 404 for an object written while it lagged. The missing-voter early return in the round runs before `watermark_advance_decision`, so the decision's `None` branch is unreachable from the shipped caller. Phase 25 (2026-12-17): **ENFORCED.** `watermark_advance_decision` proposes a boundary only if `watermark_admits(candidate, current, voter_pos)` holds for every voter (log unit 6/6): forward only, never past a voter's applied position. `bridge_I_X3` proves `b ≤ pos v` for every voter at every step from the kernel and monotone positions (`boundary_below_voters`); `cstore = κ_b` follows through the named storage hypothesis (a shard whose voters have applied through `b` has composition store `κ_b`), which is the abstraction map, not a kernel fact. `I-X3.patch` now prunes to the most advanced voter and drops the kernel check: killed. |
| `I-V1` | T | — | — | — | — | — | UNBUILT | Phase 24 step 2 dropped `inplace_view_pin_kernel`'s claim: `I_V1` is "a derived view's watermark is at or above its shard's GC boundary", and the kernel's view state machine never mentions the boundary (`verification/theorem/BridgeViewPinKernel.lean`). Step 3 (2026-12-15): only the hydrator registers as a log consumer; the view stream processor never does, so pruning can pass a view watermark. UNBUILT against #337. |
| `I-L14` | T | — | — | — | — | — | UNBUILT | Step 2: `inplace_split_merge_kernel` removed from this column; its README claim stays. Its tie-break is a strict total order over (HLC, shard id), which serves the row's "total order" sentence and makes the merged order deterministic. `I_L14` is σ-preservation, and any interleaving that keeps each input's order preserves σ, since the inputs' key ranges are disjoint, so the comparator carries no weight there. Step 3 (2026-12-15): the shipped merge only extends the survivor's range and marks the other retiring; no delta is copied (`merge::copy_phase` has no production caller). UNBUILT against #338. |
| `I-L17` | T | — | — | — | — | — | UNBUILT | Step 3 (2026-12-15): `RecordSplit` commits the map change before the redistribution, so upper-half keys route to an empty shard in between; not atomic. UNBUILT against #338. |
| `I-L1` | O | `crates/kiseki-log/src/raft/state_machine.rs::apply` | — | — | multi-node servers build `RaftShardStore` (`crates/kiseki-server/src/runtime.rs:875` at HEAD); openraft applies committed entries in index order through `crates/kiseki-log/src/raft/state_machine.rs:1225` | killed (2026-12-15) | WIRED | Step 3 (2026-12-15): multi-node only: log matching is openraft's; the repo supplies the log-store hooks and applies in index order. Single-node deployments ship a non-Raft store with one replica. No scenario compares replica logs. Step 4 (2026-12-15): `multi-node-raft.feature` "Every replica holds the same committed log" (`@lemma:I-L1`) reads each node's own replica through `LogService.ReadDeltas` after 5 writes and requires byte-identical logs once the tips meet. `verification/mutants/I-L1.patch` stamps each replica's own wall clock at apply instead of the entry's `log_index`: killed, the logs differ at every sequence. WIRED, tested not proven (log matching is openraft's; no unit). |
| `I-L3` | O | `crates/kiseki-log/src/raft/state_machine.rs::append_delta_inner` | — | — | the Raft apply only appends (`crates/kiseki-log/src/raft/state_machine.rs:699`); `ReadDeltas` serves that vector (`crates/kiseki-log/src/raft/openraft_store.rs:870`); GC and compaction drop or clone deltas, never edit one (`crates/kiseki-log/src/raft/openraft_store.rs:1314`) | killed (2026-12-15) | WIRED | Enforced by absence of any mutation path; no Anneal unit. The scenario runs the Raft path on 3 nodes; the single-node `PersistentShardStore` path is not covered. |
| `I-L15` | O | `crates/kiseki-server/src/cluster_control/state_machine.rs::apply` | — | — | split and merge propose single-shard `RecordSplit` / `RecordMerge` through control-plane Raft (`crates/kiseki-server/src/storage_admin.rs:1345`, `:1520`; forwarded to the control-plane leader by `submit_control` since step 0), applied by the control state machine | killed (2026-12-15) | WIRED | Step 2 dropped `inplace_shard_topology_kernel`'s claim: `I_L15` is a prefix-monotone, quorum-replicated control-plane log with single-step topology changes, and the row is Raft persistence and atomic update. The kernel computes shard counts, leader preference and key-range membership, which touch neither. Step 3 (2026-12-15): multi-node only (no control-plane Raft on a single node). Gap against the spec row: the gateway routing map is hydrated only on `CreateNamespace`; split and merge arms are empty, so routing goes stale after a split or merge. Step 4 (2026-12-15): `multi-node-raft.feature` "SplitShard creates the new shard's per-shard Raft group on every node" now also requires every node to know the new shard by id (`GET /cluster/shards/{id}/leader` not 404), tagged `@lemma:I-L15`. `verification/mutants/I-L15.patch` skips the control-plane `RecordSplit` proposal: killed, but at the `SplitShard` RPC ("initialize new shard: shard not found"), not at the every-node assertion. Every node, the serving one included, creates the shard only through the control-plane apply hook, so a split without the log cannot happen at all. A mutant that diverges per node would sit in the apply hook (`cluster_control/store.rs`, owner WIP), not written. Step 0 (2026-12-15): split routing moved the proposal into `submit_control`; the patch was regenerated against it and re-run: killed again, at the same RPC. WIRED, tested not proven. |
| `I-L16` | O | — | — | — | — | — | UNBUILT | Step 3 (2026-12-15): clause 3 broken: merge retires a shard without checking its intent set, and nothing proposes `RetireShard`. Clause 1 holds only within the dedup window; clause 2 is wired per batch (`committer_pipeline.rs:650`). UNBUILT against #338. |
| `I-L2` | D | `crates/kiseki-log/src/raft_shard_store.rs::run_supervisor_loop` | — | — | S3 and native writes record intents through `put_intent_and_fan` (`crates/kiseki-gateway/src/mem_gateway.rs:3523`); the supervisor self-prunes only seqs in `recent_incorporated` (`crates/kiseki-log/src/raft_shard_store.rs:1686`), filled after the delta is appended (`crates/kiseki-log/src/raft/state_machine.rs:612`) | killed (2026-12-15) | WIRED | Step 3 (2026-12-15): the supervisor removes only intents the shard state machine recorded as incorporated; the range `IntentStore::prune` has no production caller. Flag: the election-recovery filter drops gathered peer intents on a time heuristic (liveness risk; per-shard vs per-replica reading owed to the analyst). Analyst (2026-12-15): the intent set is per shard over replicas (D2b, `TheoremModel.lean`, the bridge's `heldB`), so the filter drops only the leader's gathered copy: a progress risk, not an `I-L2` violation. Step 4 (2026-12-15): `multi-node-raft.feature` "An acknowledged write survives losing the leader before incorporation" (`@lemma:I-L2`) holds the leader's committer (test-only `POST /admin/test/incorporate/pause/1`), PUTs an object (acknowledged on the intent quorum), shows no follower can read it, kills the leader, and requires the new leader to serve it. `verification/mutants/I-L2.patch` prunes every local intent each tick, incorporated or not: killed, the new leader answers 404. One baseline run also passed the time-heuristic recovery filter; one run is not evidence about it. WIRED, tested not proven. |
| `I-L5` | D | `crates/kiseki-chunk-cluster/src/lib.rs::quorum_required`; `crates/kiseki-chunk/src/crush_placement_kernel.rs::chunk_write_durable` | `inplace_crush_placement_kernel` | `Kiseki.Theorem.BridgeCrushPlacementKernel.bridge_I_L5` | the runtime sets `min_acks` from `defaults_for(cluster_size)` (`crates/kiseki-server/src/runtime.rs:1882`, `:1898`); the replication write gates the ack on it (`crates/kiseki-chunk-cluster/src/lib.rs:896`); the gateway writes chunks before the intent and propagates the error (`crates/kiseki-gateway/src/mem_gateway.rs:3605`) | killed (2026-12-17) | ENFORCED | D-5 (`multi-node-raft.feature`, `@lemma:I-L5`) passes on the real code and kills `verification/mutants/I-L5.patch`, which disables the chunk quorum gate. The defect step 3 found (the quorum capped at the peers present) was fixed red-first in `baf8f10a` and is covered by the unit test `write_returns_quorum_lost_when_peers_are_missing`, not by D-5. This evidence was first recorded under `I-CS1`; moved 2026-12-15, because Lean's `I_L5` (a referenced chunk is durable) is the lemma it serves. Only the quorum half of the row; the page-cache durability window and multipart finalize gating are not covered. Phase 25 (2026-12-17): **ENFORCED.** Every chunk ack gate (replicated and EC, early exit and final) is `chunk_write_durable(acks, min_acks, min_fragments)` via `ClusteredChunkStore::write_durable` (crush unit 8/8). `bridge_I_L5`: if `min_acks` copies make `durable(C)` and a chunk is referenced only after its gate said durable (the gateway ordering above), every referenced chunk is durable. `I-L5.patch` now makes `write_durable` ignore the kernel: killed by D-5. The quorum-of-one mutant (2026-12-15) is in git history. |
| `I-CS1` | D | `crates/kiseki-log/src/intent_fan_coalescer.rs::flush_batch`; `crates/kiseki-log/src/shard_kernel.rs::intent_quorum_met` | `inplace_log_shard_kernel` | `Kiseki.Theorem.BridgeLogShardKernel.bridge_I_CS1_kernel` | the S3 and native write paths and multipart-complete record the intent before the ack and propagate its error (`crates/kiseki-gateway/src/mem_gateway.rs:3523`, `:1446`); `put_intent_and_fan` submits to the coalescer (`crates/kiseki-log/src/raft_shard_store.rs:592`), whose shortfall branch refuses the ack | killed (2026-12-17) | ENFORCED | Decoupled-ack half only. The scenario "Write is not acknowledged without a 2-of-3 intent quorum" (`multi-node-raft.feature`, `@lemma:I-CS1`) denies incoming `intent_put` on both followers with the chunk fabric open, and requires the PUT to fail with `intent quorum`. It passes on the real code and kills `verification/mutants/I-CS1.patch` (the shortfall acks). Not covered: the POSIX synchronous emit and POSIX read-after-sync, the lemma's second conjunct. Chunk-quorum evidence first recorded here moved to `I-L5` (2026-12-15). No Anneal unit. Phase 25 (2026-12-17): **ENFORCED.** Every ack decision in `flush_batch` is `intent_quorum_met(durable, min_acks, voters)` (log unit 5/5): `min_acks` copies and a strict voter majority, so `KISEKI_MIN_ACKS` below a majority no longer acks on a minority (red test `minority_min_acks_still_needs_a_voter_majority`). `bridge_I_CS1_kernel` gets the ack conjunct from the kernel's majority composed with `bridge_I_CS1_ack`; the rest of `QuorumInv` and the POSIX read-after-sync conjunct are named hypotheses (no kernel decides the latter). `I-CS1.patch` now ignores the kernel (every flush acks): killed. The shortfall-acks mutant (2026-12-15) is in git history. |
| `I-K6` | D | `crates/kiseki-gateway/src/master_keys.rs::MasterKeyRing`; `crates/kiseki-gateway/src/mem_gateway.rs::master_key_for`; `crates/kiseki-server/src/master_key.rs::advance`; `crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs::master_epoch_kept` | `inplace_key_epoch_dedup_kernel` | `Kiseki.Theorem.BridgeKeyEpochDedupKernel.bridge_I_K6` | every chunk opens under its envelope epoch (`crates/kiseki-gateway/src/mem_gateway.rs:1720`); delta payloads under their header epoch (`crates/kiseki-gateway/src/tenant_key_cache.rs:269`); boot installs every retained epoch (`crates/kiseki-server/src/master_key.rs:144`, `crates/kiseki-server/src/runtime.rs:2377`) and the watch follows rotations (`crates/kiseki-server/src/runtime.rs:3041`, `crates/kiseki-server/src/master_key.rs:217`) | killed (2026-12-17) | ENFORCED | Step 2 deferred: the epoch-window check is a write-time admission, and `I_K6` is preserved over time. Its content is the cutover rule (`rewrap_ready_for_atomic_switch` gating retirement of an epoch), which needs a model of re-wrap progress before a bridge is more than its hypothesis. Step 3 (2026-12-15): no epoch is ever deleted and no rotation reaches data (the gateway key is the constant; the rotation monitor and re-wrap worker are not wired). Holds vacuously. UNBUILT against #109. Phase 6 (2026-12-16): no longer vacuous. Rotation is reachable (`RotateSystemKey` on the keyserver), a storage node fetches only the current epoch (`crates/kiseki-keymanager/src/keyserver_client.rs::fetch_current_master_key`), and `open_envelope` derives the DEK from the key the node holds without selecting by `system_epoch`. A node restarted after a rotation therefore fails AEAD on every chunk sealed under the earlier epoch: closed, nothing lost (the keyserver keeps every epoch, I-K21), but access is lost before any cutover. UNBUILT against #358. #358 (2026-12-16): a node holds every epoch the keyserver retains; the current one seals, every held one opens, and an epoch it does not hold is a retriable refusal. `key-management.feature` "A master-key rotation loses no access, live or across a restart (I-K6)" (`@lemma:I-K6`). `verification/mutants/I-K6.patch` (boot fetches only the current epoch) is killed by it (`verification/run-mutant.sh I-K6`); a watch that never ticks is killed too (run by hand, no patch). Gateway units in `crates/kiseki-gateway/tests/rev2_chunks.rs`. Since #366 was fixed (2026-12-16) the scenario also reads both objects after the restart. A second `@lemma:I-K6` scenario runs on a 3-node cluster: after a rotation every other node opens what the shard leader sealed under both epochs (#358). Not covered: retiring an epoch, which needs re-encryption (#365) — the Anneal unit's cutover rule still has no bridge and no caller. ENFORCED needs that bridge. Phase 25 (2026-12-17): **ENFORCED.** Which epochs a node keeps is the kernel's decision: `MasterKeyRing::retain` keeps an epoch iff `master_epoch_kept(epoch, current, retained)` (14/14 bodies), reached from boot and the rotation watch through `advance`. `bridge_I_K6`: if the node holds what the kernel keeps among what it fetched, fetches the current and every retained epoch, and every live delta's epoch is current or retained, `I_K6` holds. The last is the cutover rule; as shipped no command deletes an epoch, and cutover with re-encryption is #365 (the `rewrap_ready_for_atomic_switch` kernel stays unbridged with it). `I-K6.patch` now drops the kernel's retained input at the call site: killed by both `@lemma:I-K6` scenarios. The boot-only-current mutant (2026-12-16) is in git history. |
| `I-K21` | D | `crates/kiseki-keymanager/src/raft/openraft_store.rs::key_group_config`; `crates/kiseki-keymanager/src/raft/openraft_store.rs::open_sealed` | — | — | `kiseki-keyserver` runs the group (`crates/kiseki-keymanager/src/keyserver.rs:231`); every storage node fetches its master key from it at boot (`crates/kiseki-server/src/runtime.rs:2231`, `crates/kiseki-server/src/master_key.rs:128`) | killed (2026-12-16) | WIRED | Step 3 (2026-12-15): no Raft key-manager group is shipped: each node opens its own `PersistentKeyStore` and mints its own epoch, and the data path uses the constant master key, not the key manager. UNBUILT against #109. Phase 6 (2026-12-16, #109): the data path's master key now comes from the `kiseki-keyserver` Raft group (3 members in compose, mTLS, log sealed at rest). No command deletes an epoch (`KeyCommand` is `CreateEpoch`, `RotateToEpoch`, `MarkMigrationComplete`), and the group never snapshots, so no epoch is purged. Tests (`crates/kiseki-keymanager/tests/keyserver_group.rs`): every epoch survives a restart; three members agree and survive losing the leader; a member that lost its disk (id 1, the initializer) rejoins empty, recovers every epoch, and votes again (with it and one survivor the group commits a rotation); `compaction_never_loses_an_epoch` (slow) forces snapshots every 3 entries and restarts after 1,100 rotations. `verification/mutants/I-K21.patch` drops `SnapshotPolicy::Never`: killed, the restarted member refuses to start (`Unavailable`). WIRED, tested not proven: no kernel, no bridge. Not covered: a member whose disk is lost may re-vote in a term it already voted in (Raft assumes a durable vote). |
| `I-N3` | D | — | — | — | — | — | UNBUILT | Step 2: `inplace_node_drain_kernel` removed from this column, README claim kept. Its caught-up promotion and evict checks serve the row's ordering (add, catch up, promote, then remove), but `I_N3` (quorum and a transferable base) needs the drain protocol's model to carry them; that model is `BridgeTopologyDrainAndMerge`'s (Phase 23b), a protocol bridge, which this column does not count. Step 3 (2026-12-15): a drain only flips state after the I-N4 precheck; `execute_drain` and voter replacement have no production caller. UNBUILT against #342. |
| `I-V2` | R | — | — | — | — | — | UNBUILT | Phase 24 step 2 narrowed `inplace_view_pin_kernel`: its watermark kernel keeps `w` within the log and monotone (`watermark_within_log`) but says nothing about view content, `I_V2`'s other half, so the claim was dropped. Step 3 (2026-12-15): shipped reads bypass views and answer from the composition store, including intent-acked rows not yet in the log (ADR-047). Whether the Lean read model must include the intent set, or the code contradicts I-V2, is owed first (analyst). UNBUILT against #337. |
| `I-V3` | R | — | — | — | — | — | UNBUILT | Phase 24 step 2 dropped `inplace_view_pin_kernel`'s claim: `I_V3` is POSIX read-your-writes, and the kernel function the claim cited is the staleness bound, which is `I-CS2`'s. Step 3 (2026-12-15): the read-your-writes gate (`mem_gateway.rs:1848`) is inert: `last_written_seq` is never written. Cross-node POSIX reads have no coverage check. UNBUILT against #337. |
| `I-V5` | R | — | — | — | — | — | UNBUILT | Step 3 (2026-12-15): `ReadRequest` carries no perspective sequence; ADR-014 perspective-seq routing is not built. UNBUILT against #337. |
| `I-CS2` | R | — | `inplace_tenant_policy_kernel`, `inplace_view_pin_kernel` | `Kiseki.Theorem.BridgeViewPinKernel.bridge_I_CS2` | — | — | UNBUILT | Conditional bridge: given `I_L3` and that an object read is served by a view caught up to its log at an instant the staleness kernel accepts. Caller binding (step 3) not done. Step 3 (2026-12-15): `MemGateway::read` calls `check_staleness` (`mem_gateway.rs:1839`), which calls the kernel only for a `BoundedStaleness` view. The server creates one view, `ReadYourWrites` (`runtime.rs:2208`), and no other production path creates views, so the kernel never decides. UNBUILT against #334 (owner, 2026-12-15); unit and bridge stand. |
| `I-K9` | R | — | `inplace_tenant_policy_kernel` | `Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_K9` | — | — | UNBUILT | Conditional: every read's bound is `effective_staleness_ms`, and a HIPAA read's compliance floor is at least 2000 ms. `inplace_view_pin_kernel` removed from this column, README claim kept: its staleness check enforces a bound but does not compute `max(pref, floor)`. Caller binding (step 3) not done. Step 3 (2026-12-15): `policy::effective_staleness` has no production caller, and no shipped read applies a compliance staleness floor. UNBUILT against #334 (owner), the same missing feature as `I-CS2`; unit and bridge stand. |
| `I-L4` | I | `crates/kiseki-log/src/watermark.rs::gc_boundary` | `inplace_log_shard_kernel`, `inplace_view_pin_kernel` | `Kiseki.Theorem.BridgeLogShardKernel.bridge_I_L4_retention` | the Raft store reads the boundary (`crates/kiseki-log/src/raft/openraft_store.rs:1106`) | killed (2026-12-15) | UNBUILT | Three of five conjuncts (views, live pins, audit), from both kernels, conditional on GC checking `b' - 1` for eligibility and `b` against every live pin. Quorum and a transferable base are not the kernels'. Finding: the pin rule (protected iff `cand ≤ pin_pos`) is stricter than `I_L4` (`b' ≤ p.w`), so any live pin at or above the base freezes GC (`gc_frozen_by_live_pin`): safe, and a progress concern. Caller binding (step 3) not done. Step 3 (2026-12-15): `is_delta_gc_eligible` has no production caller. The shipped rule is the minimum over the registered consumers (`watermark.rs:55`), a generalisation of the kernel's three-way minimum. Like `I-C2`, this stops at WIRED: the kernel is a one-line minimum. Whether the audit consumer is registered is `I-A4`'s half, not checked. Step 4 (2026-12-15): on a shipped shard the hydrator is the only registered consumer (the `auto_split.rs` and `merge.rs` registrations are in test modules), so `gc_boundary`'s minimum is over one element and a min-for-max mutant is equivalent. The view and audit conjuncts have no consumer to protect them (views: #337; audit: `I-A4`, not checked). A mutant pruning 3 past the slowest consumer SURVIVED the `I-X3` scenario: the state machine prunes only on `AdvanceWatermark` apply, and the round advances only to a reported minimum, so an offset bites only if the watermark advances while a consumer is mid catch-up, a window the scenario does not create. The deciding rule on the shipped path (advance only to the slowest voter) is `I-X3`'s, whose mutant is killed. WIRED, no scenario of its own. Step 4, second pass (2026-12-15): a scenario that creates that window, "Pruning never passes the slowest consumer while another catches up (I-L4)" in `multi-node-raft.feature`, tagged `@lemma:I-L4`: two followers are paused at different positions and the first is resumed, so the watermark advances to the second's position with the tip already past it. The same patch is KILLED there, at the assertion that states the lemma (the second follower cannot serve its objects: 404). Baseline 10/10. Phase 25 (2026-12-17): **WIRED → UNBUILT against #370.** `I_L4` requires a transferable base before the boundary moves, and its docstring says pruning that leaves the base node-local violates it; shipped pruning does, until ADR-040 §D6.2 lands. The shipped boundary is also not the kernel's decision (`is_delta_gc_eligible` has no caller) and the prune path checks no pin. |
| `I-C2` | I | `crates/kiseki-log/src/raft/state_machine.rs::apply_command_at`; `crates/kiseki-log/src/shard_kernel.rs::chunk_tombstones` | `inplace_log_shard_kernel` | `Kiseki.Theorem.BridgeLogShardKernel.bridge_I_C2_kernel` | the state machine tombstones a `cluster_chunk_state` row only when its refcount reaches 0 (`crates/kiseki-log/src/raft/state_machine.rs:1122`), and every Create adds its references on all three apply paths (`apply_chunk_refs`, #343); the orphan scrub deletes only rows without a live entry (`crates/kiseki-chunk-cluster/src/scrub.rs::evaluate`, via `LogChunkOracle`) | killed (2026-12-17) | ENFORCED | Conditional (`GcByKernel`): GC drops a chunk only after the kernel admits it, with a refcount that is positive while any current state or intent references it. Caller binding (step 3) not done. Step 3 (2026-12-15): `ChunkOps::gc` and the kernel have no production caller; the decision is the tombstone-on-zero plus the scrub. Stops at WIRED (owner): the kernel is a one-liner. Scenario owed: `chunk-storage.feature:168` would not fail if a still-referenced chunk were tombstoned. Step 4 (2026-12-15): the falsifier failed its own precondition. Two identical 1 MiB PUTs dedup to one chunk with cluster refcount 1, not 2, and deleting one key drops it to 0, so the shared chunk is tombstoned while the other key references it: `increment_chunk_refcount` has no production caller (#343). The tombstone-on-zero decision is shipped; the refcount it reads is wrong. Scenario kept as the step 6 failing test (`@deferred-feature`); no mutant until it passes. Step 6 (2026-12-16): #343 fixed (`86b232a4`); the scenario runs and passes 8/8 on a 3-node cluster. Mutant: tombstone on any decrement; killed at the scenario's own assertion ("node-1 tombstoned chunk … while a live key still references it"). Stops at WIRED (owner). Phase 25 (2026-12-17): **ENFORCED**; the owner's `stops at WIRED` is superseded by the Phase 25 scope. Both tombstone sites (`DecrementChunkRefcount` and row birth with parked decrements) call `chunk_tombstones(refcount)` (log unit 7/7). The unit and bridge columns move from the tenant-policy GC kernel, which production does not call, to this one. `bridge_I_C2_kernel` under `DropByTombstone`: every drop follows a kernel tombstone over a refcount positive while a current state or pending intent references the chunk. The gateway deletes only on that tombstone; the orphan scrub reclaims absent or tombstoned rows after its TTL, so the absent-row case rests on the TTL covering the intent window (timing, not a kernel fact). `I-C2.patch` now tombstones on any decrement, ignoring the kernel: killed. I-C2b (holds) is not decided by this kernel. |
| `I-C2b` | I | — | `inplace_tenant_policy_kernel` | `Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_C2b` | — | — | UNBUILT | Conditional (`GcByKernel`), as `I-C2`. `inplace_key_epoch_dedup_kernel` dropped: its `can_shred_with_compliance` had encoded the inverse of ADR-010 §3 (`specs/escalations/2026-12-15-shred-compliance-kernel-inverts-adr-010.md`). Fixed 2026-12-17 (Phase 26 step 1); it decides shred admission, not GC, so the unit still does not claim this row. Caller binding (step 3) not done. Step 3 (2026-12-15): the shipped deletion is the orphan scrub (`scrub.rs::OrphanScrubPolicy::evaluate`), which never consults holds, and an accepted `SetRetentionHold` never leaves `kiseki-control`. Broken by reading, not yet reproduced: UNBUILT against #335. |
| `I-V4` | I | — | `inplace_view_pin_kernel` | `Kiseki.Theorem.BridgeViewPinKernel.bridge_I_V4` | — | — | UNBUILT | Conditional bridge: the kernel's expiry decision is exactly the model's pin liveness; given that GC drops a chunk only when the kernel calls every referencing pin expired and no current state references it. Caller binding (step 3) not done. Step 3 (2026-12-15): the kernel decides nothing on the shipped path. Read pins are never acquired in production: `view.proto` defines `AcquirePinRequest` but no service declares the RPC, and only acceptance steps call `acquire_pin`. `ReadPin::protects_sequence` has no production caller, and the log GC floor is the consumer-watermark minimum (`openraft_store.rs::gc_boundary`), which ignores pins. The pin half of `I_V4` holds vacuously. UNBUILT against #333 (owner, 2026-12-15); unit and bridge stand. |
| `I-T1` | N | — | `inplace_tenant_policy_kernel` | `Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_T1` | — | — | UNBUILT | Conditional: every plaintext in tenant `u`'s cache was admitted by `is_same_tenant_u128` against `u`, under an injective id encoding. Caller binding (step 3) not done. Step 3 (2026-12-15): `check_org_id_isolation` has no production caller. The read path compares tenants inline (`crates/kiseki-gateway/src/mem_gateway.rs:1819`); the kernel is an equality. Not yet mapped: the bridge's hypothesis concerns what enters a tenant's cache, not the read check. In the model, `cache u` is the client library cache on u's compute nodes (`TheoremCrypto.lean:101`); the shipped one is `CacheManager`, built by the FFI and Python bindings (`crates/kiseki-client/src/ffi.rs:34`, `python.rs:62`). The candidate point is the server-side tenant check its fills pass through; the fetch path from binding to gateway is not yet traced. Step 3 completed (2026-12-15): no shipped client fills a library plaintext cache. `CacheManager` is read but never filled (FFI canonical fetch, write and stage are TODO stubs, `ffi.rs:9`, `:252`, `:294`, `:349`; Python and the CLI only construct and wipe it), and `ClientCache` has no production user. FUSE relies on the kernel page cache (`fuse_daemon.rs:78` `keep_cache`), filled from gateway reads that pass the inline compare (`mem_gateway.rs:1820`). That compare cannot fire on a shipped surface: S3 serves every request as the bootstrap tenant and a failed SigV4 check falls back to it (`s3_server.rs:89` `resolve_tenant`). So a mutant deleting it survives every scenario a shipped server can run. UNBUILT against #117 and `specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md` row 1. |
| `I-T3` | N | — | — | — | — | — | UNBUILT | Step 3 (2026-12-15): no tenant KEK on the shipped path and a constant master key. Phase 6 (2026-12-16): the constant is gone (#109). #332 (2026-12-16): the master key alone no longer opens a tenant's data (I-K4, WIRED); a DEK also needs an object secret stored only wrapped under the tenant KEK. Still not met: one `kiseki-server` process serves every tenant and caches each tenant's KEK and root it serves (`crates/kiseki-gateway/src/tenant_key_cache.rs::TenantKeyCache`, Internal mode, ADR-028), and the keyserver delivers any tenant's keys to any `fabric` certificate. That is a shared system process holding tenant keys, against I-T3 and Ax-K. UNBUILT against #364 (architect decision owed). |
| `I-K1` | N | `crates/kiseki-crypto/src/object_key.rs::seal_object` | — | — | gateway seals before every chunk write: `crates/kiseki-gateway/src/mem_gateway.rs:3180` (write), `crates/kiseki-gateway/src/mem_gateway.rs:1308` (multipart part); every persistence path takes `Envelope` (`crates/kiseki-chunk/src/store.rs:111`) | killed (2026-12-16) | WIRED | ENFORCED needs an Anneal unit and a bridge; none exists for I-K1. `Envelope`'s fields are `pub` (`crates/kiseki-crypto/src/envelope.rs:22`), so a path that builds one around plaintext is not excluded by type. The scenario covers the single-node S3 write path, not ADR-048 slab tiering. 2026-12-16 (#332): the gateway now seals with `seal_object`; `verification/mutants/I-K1.patch` was rewritten to bypass encryption there (it had mutated `seal_envelope`, which the gateway no longer calls) and is killed by the scenario (`verification/run-mutant.sh I-K1`). |
| `I-K2` | N | `crates/kiseki-crypto/src/object_key.rs::seal_object` | — | — | the gateway seals before any chunk leaves the process (`crates/kiseki-gateway/src/mem_gateway.rs:3180`); the fabric encodes the `Envelope` it is handed (`crates/kiseki-chunk-cluster/src/peer/grpc.rs:122`) | killed (2026-12-16) | WIRED | 2026-12-16 (#332): the gateway seals with `seal_object`; `verification/mutants/I-K2.patch` was rewritten to bypass encryption there (it had mutated `seal_envelope`, no longer called) and is killed by the scenario (`verification/run-mutant.sh I-K2`). The scenario taps every Raft and fabric hop of a plaintext-transport 3-node cluster. In-process hops (gateway to log and chunk on one node) have no wire and are not observed. No Anneal unit. |
| `I-K4` | N | `crates/kiseki-crypto/src/object_key.rs::seal_object`; `crates/kiseki-crypto/src/object_key.rs::open_object`; `crates/kiseki-gateway/src/mem_gateway.rs::open_chunk` | — | — | the gateway seals every chunk with `seal_object` under a DEK that needs the object secret (`crates/kiseki-gateway/src/mem_gateway.rs:3180` write, `crates/kiseki-gateway/src/mem_gateway.rs:1308` multipart part); every chunk read goes through `open_chunk` (`crates/kiseki-gateway/src/mem_gateway.rs:2346`), which unwraps the secret under the tenant KEK and refuses a reference without one (`crates/kiseki-gateway/src/mem_gateway.rs:1697`) | killed (2026-12-16) | WIRED | #332 phases 4-6 (2026-12-16). `verification/mutants/I-K4.patch` reverts the gateway to Rev 1 (`seal_envelope`/`open_envelope`, master key only); it is killed by `crates/kiseki-gateway/tests/rev2_chunks.rs::the_master_key_alone_opens_no_chunk` and by `key-management.feature` "Holding the master key does not open a tenant's data (I-K4)" (`@lemma:I-K4`, a running node whose keyserver is gone refuses a GET once its tenant keys expire; `verification/run-mutant.sh I-K4`). The derivation mutant (Rev 2 drops the secret), `verification/mutants/I-K4-derivation.patch`, is killed by `crates/kiseki-crypto/tests/object_key.rs`. Delta payloads are sealed the same way (I-K3, family table). ENFORCED needs an Anneal unit and a bridge; none exists. The master-key half of I-T3 is closed by this row; the shared-process half is not (#364). |
| `I-K10` | N | `crates/kiseki-crypto/src/chunk_id.rs::derive_chunk_id`; `crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs::chunk_id_keyed` | `inplace_key_epoch_dedup_kernel` | `Kiseki.Theorem.BridgeKeyEpochDedupKernel.bridge_I_K10` | the gateway write derives every chunk id through it (`crates/kiseki-gateway/src/mem_gateway.rs::chunk_identity`, `crates/kiseki-gateway/src/mem_gateway.rs:1668`, called by the write at `:3123` and the multipart part at `:1306`), which calls the dedup kernel (`crates/kiseki-crypto/src/chunk_id.rs:115`) | killed (2026-12-17) | ENFORCED | Step 2: `inplace_key_epoch_dedup_kernel` removed from this column, README claim kept. `dedup_mode_admissible` checks that a tenant-isolated policy has an HMAC key, which serves the row, but `I_K10` (`IdsOk`) is about which ID form a chunk carries, which the kernel does not decide. Step 3 (2026-12-15): single-tenant posture only. Every write uses the bootstrap tenant's dedup key whatever the request's tenant; no per-org dedup policy is read by the gateway; `kiseki-control` still defaults to `CrossTenant`, contradicting the amended I-K10. Step 4 (2026-12-15): `chunk-storage.feature` "A chunk id is keyed, never the plain hash of its content" (`@lemma:I-K10`) recomputes the unkeyed hash of each plaintext piece and requires no chunk id to equal it. `verification/mutants/I-K10.patch` drops the tenant key from the keyed BLAKE3 branch of `derive_chunk_id`: killed. The shipped server always passes `TenantIsolated` (`runtime.rs:2296` at HEAD), so `IdsOk` holds for the one shipped tenant; the opt-in hash form has no shipped path, and which tenant's key is used is a (N) isolation question, not `IdsOk`. WIRED, tested not proven. #332 (2026-12-16): the dedup key is now per tenant, derived from that tenant's root (`tenant_dedup_key`, `crates/kiseki-gateway/src/mem_gateway.rs::chunk_keys`); the bootstrap-tenant key installed for every tenant is gone, so the Step 3 single-tenant caveat no longer holds. `kiseki-control`'s `CrossTenant` default and the missing per-org policy read remain. Phase 25 (2026-12-17): **ENFORCED.** The ID form is the kernel's decision: `derive_chunk_id` refuses an inadmissible mode, then branches on `chunk_id_keyed(policy_code)` (keyed exactly for `TenantIsolated`), proven in `inplace_key_epoch_dedup_kernel` (13/13 bodies). `bridge_I_K10`: if every chunk ID takes the form that kernel chose, for a code that is 1 exactly when the owner is on keyed IDs, `IdsOk` holds for every artifact. `I-K10.patch` now ignores the kernel (every id the plain hash): killed by the `@lemma:I-K10` scenario (`verification/run-mutant.sh I-K10`). Outside the bridge, recorded: the policy is per gateway, and `kiseki-control`'s `CrossTenant` default is not read by the gateway. |
| `I-K15` | N | — | `inplace_tenant_policy_kernel` | `Kiseki.Theorem.BridgeTenantPolicyKernel.bridge_I_K15` | — | — | UNBUILT | Conditional: a cached KEK is gone once its kernel-accepted TTL has passed since the destroy, and `β ≥ 300` s. `inplace_key_epoch_dedup_kernel` dropped: none of its seven functions touches a cache TTL. Caller binding (step 3) not done. Step 3 (2026-12-15): no shipped path obtains or caches a tenant KEK, so there is no KEK cache whose TTL the kernel could bound (`KeyCache` is built only in its own tests; `policy::validate_cache_ttl` has no production caller). The cache arrives with ADR-003 Rev 2: UNBUILT against #332 (owner); unit and bridge stand. |
| `I-L7` | N | — | — | — | — | — | UNBUILT | Step 3 (2026-12-15): delta payloads (composition id, namespace, size, object name) are stored as `DeltaPayload { ciphertext: payload.clone(), auth_tag: vec![] }`, unsealed, on every replica. UNBUILT against #340. |
| `I-Auth1` | N | — | — | — | — | — | UNBUILT | Phase 24 step 2 dropped `inplace_spiffe_san_kernel`'s claim: `I_Auth1` is confinement of edge (wire) artifacts, and the kernel checks that a SAN's trust domain and path are non-empty, which constrains no term on the wire. The revocation sentence of the row is unbuilt (step 6). Step 3 (2026-12-15): no listener consults revocation (`crl_path` is never read); the Raft listener is plaintext even with TLS configured; S3 and NFS fall back to plaintext on a TLS config error. The Lean statement (edge artifacts sealed per tenant) has no separate decision point. UNBUILT against #339. Partly built 2026-12-16 (GH #339): `runtime.rs::listener_tls` applies the CRL on the S3, NFS, pNFS DS, fabric TCP-framed, data-path gRPC and advisory gRPC listeners (the gRPC two via `grpc_tls::incoming`) and fails closed; two `@lemma:I-Auth1` scenarios in `authentication.feature`; a mutant that drops the CRL was killed (not recorded as a patch: Raft requires mTLS with the storage-node role and applies the CRL (2026-12-16). The row stays UNBUILT: the advisory stream, the native TCP-framed binding and the keyserver's gRPC listener are not covered (owner decision: left UNBUILT, #339). |
| `I-WA5` | N | — | — | — | — | — | UNBUILT | Step 2: `inplace_advisory_telemetry_budget_kernel` removed from this column. Its k-anonymity floor and fixed response sizes serve the row's anti-inference sentences, which the symbolic `I_WA5` (plaintext confinement) does not model, so it supports the row and not the lemma; the README claim stays. `BridgeAdvisoryIsolation.bridge_WA5` (Phase 23c) proves `I_WA5` from the protocol module, not from a kernel, so it does not fill this table's bridge column. Step 3 (2026-12-15): the served `subscribe_telemetry` returns `unimplemented`; the k-anonymity kernel is called only from tests. Holds vacuously. UNBUILT against #341. |
| `I-CC12` | N | — | `inplace_client_cache_kernel` | `Kiseki.Theorem.BridgeClientCacheKernel.bridge_I_CC12` | — | — | UNBUILT | Conditional: from `τd + 1 + bound` the client observes the destroyed status, a `true` wipe decision leaves nothing of `t` unsealed in `t`'s cache, and `β` covers the health interval. Uses both `shred_detection_latency_bound_ms` (bound ≤ health) and the wipe decision. Caller binding (step 3) not done. Step 3 (2026-12-15): `check_key_health_and_wipe` has no production caller, nothing in production sets `KeyHealth::Destroyed`, and `shred_detection_latency_bound_ms` is uncalled. The client never detects a crypto-shred. UNBUILT against #341. |
| `I-A1` | A | `crates/kiseki-audit/src/store.rs::append` | `inplace_audit_policy_kernel` | `Kiseki.Theorem.BridgeAuditPolicyKernel.bridge_I_A1_append_only` | the server builds the in-memory `AuditLog` (`crates/kiseki-server/src/runtime.rs:1204`); `AuditLog::append` takes the next sequence from the kernel (`crates/kiseki-audit/src/store.rs:145`) | killed (2026-12-15) | ENFORCED | One conjunct only: append-only, through a sequence-keyed store, below `u64::MAX` (the kernel saturates and reuses the tip there, `saturation_reuses_tip`). The quorum-durability conjunct is not the kernel's and is unbridged. Caller binding (step 3) not done. Step 3 (2026-12-15): the kernel decides on the shipped path. Step 4 (2026-12-15): `chunk-storage.feature` "The audit log keeps every event in strictly increasing sequence order" (`@lemma:I-A1`) records two refused repairs on a real cluster and asserts both remain, with strictly increasing sequences. `verification/mutants/I-A1.patch` replaces the kernel call with one that stops advancing after 1: killed on the ordering assertion (`[1, 1, 1]`). An earlier mutant that left every sequence at 0 was killed only because `query` hides sequence 0, not by the ordering check, and was replaced. Proof-backed for the append-only conjunct only; quorum durability is not built (the shipped audit log is in memory). |
| `I-A2` | A | `crates/kiseki-audit/src/store.rs::query`; `crates/kiseki-audit/src/store.rs::in_query_scope` | `inplace_audit_policy_kernel` | `Kiseki.Theorem.BridgeAuditPolicyKernel.bridge_I_A2` | `/admin/audit/query` routes to `api_audit_query` (`crates/kiseki-server/src/web/admin_extra.rs:2717`), which reads the local store through `AuditLog::query` (`crates/kiseki-server/src/web/admin_extra.rs:2753`), which reads only the requested tenant's shard (`crates/kiseki-audit/src/store.rs:153`) | killed (2026-12-17) | ENFORCED | Conditional bridge: the export is the filter the kernel decides, every record carrying a tenant. Finding: the row's "+ relevant system events" is neither in `I_A2` nor done by the kernel, which drops every tenantless event. Caller binding (step 3) not done. Step 3 said the kernel decides on the shipped export path; step 4 (2026-12-15) shows it does not. `control-plane.feature` "A tenant's audit export holds no other tenant's events" (`@lemma:I-A2`, own cluster with `KISEKI_AUDIT_CROSS_TENANT_READ`) kills `verification/mutants/I-A2.patch` (`query` reads every shard), but a probe mutant making `include_in_tenant_export` always admit SURVIVED: the kernel filters only peer replies, and a correct peer queried for tenant B returns only tenant B's shard. Isolation is decided by the store's shard selection, which no unit verifies. Phase 25 (2026-12-17): **ENFORCED.** Every local `query` body (`AuditLog`, `RaftAuditStore`, the openraft state machine) and the peer merge apply `in_query_scope`, which is `include_in_tenant_export` for a tenant query, so isolation is the kernel's decision, not the shard selection's (unit test `query_scope_is_the_kernel_decision`). `bridge_I_A2`'s `hX` (export = the kernel's filter) holds for the unrestricted export (`from = 0`, no type filter, `limit` at least the shard length); `from`, type and `limit` only narrow it. `I-A2.patch` now reads every shard and drops the kernel filter: killed (reading every shard alone no longer leaks). Still owed: a completeness mutant (drop own-tenant events). |
| `I-A3` | A | — | — | — | — | — | UNBUILT | Phase 24 step 2 dropped `inplace_audit_policy_kernel`'s claim: `I_A3` is plaintext confinement of audit artifacts, and the kernel decides tenancy, not content. Step 3 (2026-12-15): no shipped decision to bind. `I_A3` (`TheoremNLemmas.lean:40`) is plaintext confinement of audit artifacts; it holds today because `AuditEvent` has no data field, and nothing checks emitter description strings (e.g. the shred `reason`). The admin-view filter is wired but is not what the lemma states. Step 4 (2026-12-15), read: every shipped `description` is system-level (chunk and repair ids and error text, `storage_admin.rs:1693`, `:1710`; master-key epochs, `kiseki-keymanager/src/store.rs:233`; the NFS fallback notice, `metrics.rs:843`; the operator's shred `reason`, `event.rs:168`). No emitter copies tenant object data or names, because no data-path event is recorded at all (#336). So the lemma holds by absence; no check exists to mutate. UNBUILT against #336: the confinement check is owed when data-path events land. |
| `I-A6` | A | — | — | — | — | — | UNBUILT | Step 3 (2026-12-15): `set_tuning_params` writes a tracing line, not the audit log. UNBUILT against #336. |
| `I-A7` | A | — | — | — | — | — | UNBUILT | G40e (2026-12-15): `I_A7` gained a fifth conjunct, `WindowedRecorded E .replicationBlocked`, so ADR-057 R2's sampling meets the lemma. A falsifier must cover both the per-event classes and the window. Step 3 (2026-12-15): Only key destruction (`/admin/keys/shred`) and cross-tenant audit reads are recorded; rotation, policy, topology and `ReplicationBlocked` are not. UNBUILT against #336. |
| `I-T4c` | A | — | — | — | — | — | UNBUILT | Step 3 (2026-12-15): The pool RPCs in `storage_admin.rs` emit no audit. UNBUILT against #336. |
| `I-D2` | A | — | — | — | — | — | UNBUILT | Step 2 dropped `inplace_crush_placement_kernel`'s claim: the row and `I_D2` (`Recorded E .device`) require device transitions to be audited; the kernel validates transitions and records nothing. Step 3 (2026-12-15): The device RPCs in `storage_admin.rs` emit no audit. UNBUILT against #336. |
| `I-N6` | A | — | — | — | — | — | UNBUILT | Step 3 (2026-12-15): Drain events go to `node_lifecycle.rs`'s private `audit` Vec, never to `AuditLog`. UNBUILT against #336. |
| `I-NG7` | A | — | — | — | — | — | UNBUILT | Step 3 (2026-12-15): No data-plane event is emitted; the native SAN interceptor uses `NullAuditSink`. UNBUILT against #336. |
| `I-NG23` | A | — | — | — | — | — | UNBUILT | G40d (2026-12-15): renewals are outside E_sec, so `I_NG23 := Recorded E .lease`. The protocol bridge `bridge_I_NG23` (not counted in this column) is now unconditional. Step 3 (2026-12-15): Lease acquire and release in `native/server.rs` emit no audit. UNBUILT against #336. |
| `I-WA8` | A | — | — | — | — | — | UNBUILT | Step 2, corrected by G40's second pass: `inplace_advisory_telemetry_budget_kernel` removed from this column, README claim kept. Its `batched_audit_should_emit` decides the row's hint-batching half; hint events are not in the closed E_sec table, so it serves no (A) class. `I_WA8` (route (a) for lifecycle events) needs evidence from the lifecycle audit emitters, none yet. Whether hint events belong in E_sec is G40a, open. Step 3 (2026-12-15): The advisory workflow RPCs emit no audit. UNBUILT against #336. |
<!-- lemma-obligations:end -->

## Known coverage gaps in *this document*

**The native-gateway family (`I-NG*`, ADR-042) has no section at all.** There is
exactly one `I-NG` row in this file and it sits inside the verified-status table
below (I-NG11). Meanwhile `crates/kiseki-proto/src/native_gateway_kernel.rs`
proves 10 functions spanning `I-NG6c`, `I-NG9`, `I-NG11`, `I-NG12`, `I-NG14`,
`I-NG18`, `I-NG19`, `I-NG22`, `I-NG24`, `I-NG26` and `I-NG28` — so an entire
invariant family is Proven with no intended-enforcement row to check it against.
Writing that section is Phase 22a work; until then the family is not merely
unverified, it is unmapped.

Row-count arithmetic, since the numbers in this file have been quoted
inconsistently: **128** lines begin with `| I-`, of which **11** are the
verified-status table and **117** are per-family data rows across 17 sections.
Earlier text citing "137 rows" counted table headers and separators.

### The gap is far wider than the `I-NG` family (measured 2026-12-14)

The section above admitted one unmapped family. Measured against the
catalogue — every `I-*` ID defined in `specs/invariants.md` diffed against
every ID appearing **anywhere** in this document, headers and prose
included — **76 of 211 defined invariants (36%) are absent from this file
entirely**:

| Family | Unmapped | IDs |
|---|---|---|
| `I-NG` | 17 | 2, 3, 4, 5, 6a, 6b, 7, 8, 10, 13, 15, 16, 20, 21, 23, 25, 27 |
| `I-DI` | 13 | 1–13 (whole family) |
| `I-CC` | 11 | 2, 3, 5, 6, 7, 8, 9, 10, 11, 13 |
| `I-CP` | 7 | 2, 3, 4, 5, 5b, 9, `I-CP-Move` |
| `I-FUSE` | 6 | 2–7 |
| `I-K` | 6 | 15–20 (whole post-backpass block) |
| `I-SE` | 6 | 1–6 (whole family) |
| `I-TQ` | 4 | 1–4 (whole family) |
| `I-O` | 3 | 7, 8, 9 |
| `I-A`, `I-C`, `I-SF`, `I-WA` | 1 each | `I-A5`, `I-C7`, `I-SF8`, `I-WA19` |

Four families — `I-TQ`, `I-SE`, `I-DI` and the `I-CP-Move` row — are
unmapped because they were only promoted into the catalogue on 2026-12-14;
before that they were not specified anywhere, so this document could not
have mapped them. The other 50 predate that and have no such excuse.

Two cautions on reading the table:

1. **This measures mention, not coverage.** An ID counted as "mapped" may
   appear only in a prose aside or a range like `I-C1..C8`, not in a
   family-table row with an intended enforcement location. The row-level
   gap is therefore **at least** 76, and the honest reading of this
   document's coverage is weaker than the number suggests.
2. **An earlier audit put this at "68 of 185".** That figure does not
   reconcile with this one under either method and should not be reused —
   subtracting the 26 IDs promoted on 2026-12-14 gives 50, not 68. Use the
   measurement, not the recollection.

Closing the gap is not a documentation chore that can be done by pattern:
a row asserts an *intended* enforcement location, which is a design
decision per invariant. Until those decisions are made and recorded,
**this document's silence about an invariant must not be read as that
invariant being enforced, unenforced, or anything at all.**

---

## Verified enforcement status (2026-12-11, extended 2026-12-13)

These are the only rows checked against the implementation. Everything else in
this document is **UNVERIFIED**.

**Read `—` in the per-family `Enforced` columns as "never checked", not as
"not enforced"** — and note that it equally cannot mean "checked and fine".
The 2026-12-11 pass deep-read 40 rows and found 19 not enforced, but recorded
only the clearest; the ~21 rows that were fine were never written down. Of
**119** family-table rows, **19** now carry a verdict and **100 do not**.
**I-C8 is the first row ever marked `ENFORCED`** (2026-12-13) — and it earned
that verdict the awkward way: it was reported to me as *unenforced*, because
the journal its own spec names has no caller. Reading the sync path showed the
guarantee is met by something stronger. Both halves matter for Phase 22c: a
missing caller is not proof of a missing guarantee, and a verdict of ENFORCED
can still carry a spec correction. Phase 22c is the pass that closes the rest,
and it must record positives as it goes.

Statuses:

- **ENFORCED** — the shipped execution path applies the rule
- **PARTIAL** — some conjuncts or behaviours apply; others do not
- **UNBUILT** — the enforcement point does not exist in production code
- **DIVERGENT** — production applies a *different* rule than the one specified

| Invariant | Status | Evidence |
|---|---|---|
| I-D5 (safe device removal) | **UNBUILT** | `can_remove_device_state` proven but has no caller. `ManagedDevice` (the only type carrying `state` + `chunk_count`) is constructed **only inside `#[cfg(test)]`** — `device.rs:233` opens the test module, all four `::new` sites are below it. `DeviceState` appears nowhere in production outside `device.rs`/`evacuation.rs`/kernels. `RemoveDevice` (`kiseki-server/src/storage_admin.rs:598`) has only `PoolDevice { id, online }` — neither input exists at runtime. Needs device-lifecycle tracking as a subsystem. |
| I-C2b (retention hold vetoes GC) | **UNBUILT** | Two disjoint registries. `SetRetentionHold` writes the **namespace** registry (`kiseki-control/src/grpc/control_service.rs:366`); the live GC path (`kiseki-chunk/src/store.rs:704`, `persistent_store.rs:962`) filters on **per-chunk** `retention_holds`, and nothing in production calls `ChunkOps::set_retention_hold`. No bridge is currently possible: `arch-check` forbids `kiseki-control` → `kiseki-chunk` (no push), and chunk entries carry **no `namespace_id`** (no pull join key). Needs namespace attribution on chunks. |
| I-C8 (bitmap crash-safety) | **ENFORCED — by a different mechanism than specified** | The rule holds; ADR-029's `device_alloc` intent journal does not implement it. `kiseki-block`'s `Journal` (`journal.rs`, exported `lib.rs:51`) has **zero** production callers — `Journal::open`, `record_alloc`, `record_free`, `mark_applied`, `unapplied` and both `JournalOp`/`JournalEntry` all return 0 outside their own module. What enforces it instead: `sync_per_write` defaults true (`kiseki-chunk/src/persistent_store.rs:221,262,348`), so `write_chunk` calls `device.sync()` inline (`:415`), and `sync()` is `flush_bitmap()` (primary + mirror) + `sync_all()` (`kiseki-block/src/file.rs:157,312`; same in `raw.rs:208,341` and `uring_file.rs:239,524`). Synchronous apply is strictly stronger than journal-then-replay — there is no window to replay. `BitmapAllocator` itself is pure in-memory (no fsync, no journal); the backends own persistence. **Residual, not a durability gap**: the `Journal` type is dead code, and `device_alloc` is a name with zero code occurrences ever. Verdict reached 2026-12-13 after a reported "unenforced" finding proved wrong on reading the sync path. |
| I-A4 (audit is a delta-GC floor) | **UNBUILT** | `is_delta_gc_eligible` and `audit_consumer_allows_delta_gc` both proven, both orphans. `gc_boundary()` (`kiseki-log/src/watermark.rs:54`) takes `min()` over registered consumers, but the only consumer registered in production is `HYDRATOR_CONSUMER`; `"audit"` appears as a watermark key only in a `#[cfg(test)]` fixture. Root cause: **`kiseki-audit` never reads the delta log** — `AuditStore::append(event)` is a push API, so there is no audit position to register. |
| I-N3 / I-SF3 (learner catch-up before promotion) | **UNBUILT** | `can_promote_caught_up_learner` proven, orphan. `RaftMembershipAdapter` (`kiseki-common/src/raft_adapter.rs:39`) exposes `add_learner`/`replace_voter`/`voter_ids` with no way to observe catch-up, and has **no production implementation** despite the module doc citing one in `kiseki-raft` — only `CapturingAdapter` (`#[cfg(test)]`) and `RaftTestCluster`. `execute_drain`/`drive_voter_replacements` have no production caller, so the unguarded promotion never executes. |
| I-N1 / I-N5 (node drain) | **PARTIAL** | `request_drain` genuinely performs the I-N4 RF-floor precheck, the state transition, the audit event, and emits `TopologyEvent::NodeDraining` — which **does** steer native clients away (`kiseki-client/src/native/edge_selector.rs`) and recall pNFS layouts (`kiseki-gateway/src/pnfs.rs:978`). It does **not** migrate shards or replace Raft voter slots. `POST /api/drain` now returns `202` with explicit `performed`/`not_performed` rather than a bare `200 ok`. |
| I-L12 (round-robin leader placement) | **UNBUILT** | `prefer_leader_candidate` proven; its only wrapper `select_min_leader_node` (`kiseki-control/src/shard_topology.rs:120`) has zero callers. `kiseki-log/src/auto_split.rs:106` hardcodes `NodeId(1)`. The row below even says it "replaces auto_split.rs:107" — still aspirational. |
| I-L13 (shard merge admission) | **UNBUILT** | The merge *mechanism* exists (`LogOps::merge_shards`), but the `<25%`/24h admission scanner this document describes does not. `merge.rs:110` checks adjacency + not-busy only; `check_merge_ratio` (`merge.rs:275`) has no production callers; `combined_under_quarter_ceiling` and `can_merge_adjacent_shards` are orphans. |
| I-PN1 (DS file-handle validity) | **PARTIAL** | Revocation, MAC and expiry are enforced across the DS path (`pnfs_ds_server.rs:445`, `:458`). The proven rule's fourth conjunct `stripe_index == 0` is not — `:503`/`:590` deliberately *accept* non-zero stripe_index for pre-15c.9 layouts. Not exploitable (`stripe_index` is inside the MAC payload) but spec and code disagree. Decision taken 2026-12-11: split the predicate; not yet implemented. |
| I-WA16 (hint payload admission) | **DIVERGENT** | Proven rule rejects over-budget payloads outright ("never silently truncated"); `kiseki-advisory/src/policy.rs:196` **truncates**. |
| I-NG11 (per-tenant stream cap) | **DIVERGENT** | Enforced **client-side** only (`kiseki-client/src/native/stream_slot.rs:52`), bypassable by a hostile tenant; the server's `max_streams_per_tenant` has no read site. Semantics also differ: production treats `cap == 0` as *unlimited*, the proven rule rejects everything at `max == 0`. |
| I-WA5 (k-anonymity floor) | **PARTIAL** | Proven rule is `max(5, policy_k)`; `kiseki-advisory/src/telemetry.rs:134` hardcodes `K_ANONYMITY_THRESHOLD = 5`, so a policy-configured higher k is ignored. |
| I-T2 (quota enforcement) | **UNBUILT** | `check_quota_consumption` (`kiseki-control/src/tenant.rs:125`) has **zero callers**. No write path checks quota. Unlike the rows above this one it has no hits under `verification/`, so this is specified-but-unenforced, not proven-but-unenforced. *(2026-12-13: named by the 2026-12-11 pass, re-verified.)* |
| I-V4 (MVCC pin TTL) | **UNBUILT** | No pin reaper. `expire_pins` (`kiseki-view/src/view.rs:92`, impl `:328`) is called only from `kiseki-acceptance/tests/steps/view.rs` (`:166`, `:531`, `:538`). Pins therefore never expire in production, so the TTL is advisory. *(2026-12-13: re-verified.)* |
| I-D2 (device state transitions audited) | **UNBUILT** | `DeviceStateTransition` (`kiseki-chunk/src/device.rs:143`) is constructed only at `:313`, past the `#[cfg(test)]` boundary at `:233`. No production path emits it. *(2026-12-13: re-verified.)* |
| I-A6 (tuning changes audited) | **UNBUILT** | `SetTuningParams` (`kiseki-server/src/storage_admin.rs:945`) emits nothing. Three compounding problems: (a) the only `TuningParameterChanged` in the tree is a struct declared **inside a unit test body** (`kiseki-control/src/storage_admin.rs:779`) which sets `old_value: 100` and then asserts `event.old_value == 100` — a self-asserting test named `compaction_rate_change_audited`; (b) its three BDD steps (`kiseki-acceptance/tests/steps/admin.rs:1115`, `:1119`, `:1124`) are bound to **no scenario at all** — zero `.feature` hits — and two of them are `todo!()`, so nothing ever runs them; (c) `then_tuning_values` (`:1124`) builds two local `CompactionConfig`s and asserts they differ, which is self-witnessing but invisible to `self-witnessing-steps.py` because the values are locals rather than world state. *(2026-12-13: found during the 22c inspection.)* |
| I-L6 (hard shard ceiling) | **UNBUILT** | No background shard monitor. `compute_split_plan` (`kiseki-log/src/split.rs:137`) and `check_and_plan` (`:181`) are the only production callers of `SplitConfig::should_split`, and **both have zero callers outside `split.rs`**. Compounding: `should_split` passes literal `0, 0` for the two throughput arguments (`split.rs:46-47`), so even once driven the 3-D kernel check degenerates to 2-D. *(2026-12-13: re-verified and extended.)* |
| I-L11 (cluster ratio floor split trigger) | **UNBUILT** | No topology-change evaluator. `check_ratio_floor` and `evaluate_ratio_floor` are called only from `kiseki-acceptance/tests/steps/cluster.rs` (`:802`, `:824`, `:898`, `:915`, `:1070`). ADR-033's background evaluator does not exist. *(2026-12-13: re-verified.)* |
| I-K12 (system key manager HA) | **PARTIAL** | Built 2026-12-16 (#109): `kiseki-keyserver` runs the key group as its own Raft group over mTLS (keyserver-role certificates on both ends), three members in compose, the same quorum standard as a shard log; members agree on one key, survive losing the leader, and a member that lost its disk is restored (`crates/kiseki-keymanager/tests/keyserver_group.rs`). Not met: a follower refuses `RotateSystemKey` instead of forwarding it (#359). The invariant's "unavailability blocks all chunk writes cluster-wide" no longer describes the shipped behaviour: by the owner's decision (2026-12-15) a node keeps its key in memory if the keyserver goes away later, so only a node that is booting is blocked. Spec text, analyst's to amend; recorded in the #109 escalation. |

**Rows whose stated enforcement point does not exist.**

*The Go-tree rows are fixed (2026-12-12).* All 11 rows that cited a
`control/pkg/...` or `control/cmd/...` Go tree — which was never written, and
of which the repository contains no trace: no `control/` directory and no
first-party `.go` file — now name the real Rust module that owns the policy, or
say UNBUILT. Each replacement was checked for the relevant concept before being
cited, so one phantom was not swapped for another:

| Row | Was | Now |
|---|---|---|
| I-T2 | `control/pkg/policy` | `kiseki-control/src/policy.rs` |
| I-T4 | `control/pkg/iam` | `kiseki-control/src/iam.rs` |
| I-K9 | `control/pkg/policy` | `kiseki-control/src/policy.rs` |
| I-K14 | `control/pkg/policy` | `kiseki-control/src/policy.rs` |
| I-A2, I-A3 | `control/pkg/audit` | `kiseki-audit` + `kiseki-server/src/web/admin_extra.rs` |
| I-CS3 | `control/pkg/federation` | `kiseki-control/src/federation.rs` |
| I-WA7 | `control/pkg/policy` | `kiseki-control/src/policy.rs` + `kiseki-advisory/src/budget.rs` |
| I-WA12 | `control/pkg/policy` | `kiseki-control/src/advisory_policy.rs` |
| I-WA17 | `control/pkg/policy` | `kiseki-advisory/src/workflow.rs` + `kiseki-control/src/policy.rs` |
| I-Auth4 | `control/cmd/kiseki-control` | **UNBUILT** |

I-Auth4 is the one that could not be rehomed. Its mechanism is "gRPC server
binds to management network only", and nothing implements it: no `admin_addr`,
no separate listener bind, no management-network config anywhere in `crates/`.
The `kiseki-admin` binary is a client, not a separately-bound server. Its
`Proven` column also cited
`tenant_policy_kernel::access_request_transition_valid`, which proves
access-request state transitions and says nothing about network binding — a
reminder that the `Proven` column needs the same row-by-row scrutiny as the
rest, since a predicate can be real, proven, and still not about the row.

**Correcting these paths changes no verdict.** Every affected row keeps
`Enforced: —`. Naming the right module is a precondition for checking
enforcement, not a substitute for it.

*Still outstanding.* ~15 rows
name symbols with zero repository occurrences, including `rebuild_view`
(I-V1), `encrypt_chunk` (I-K1 — the real API is `ChunkCipher::seal`),
`crypto_shred` (I-K5 — really `shred_tenant`, in a different crate), the
`DrainNode`/`CancelDrain` RPCs (I-N1 — drain
is HTTP-only), `trigger_transfer_leader()` (I-N2), `GetNamespaceShardMap`
(I-L15), the whole `LayoutManagerOps` trait (I-PN4/5/6/8), and `RAFT_INLINE_MBPS`
(I-SF7 — it is an env var). Additionally I-T2 has no quota check on any write
path (`check_quota_consumption` has zero callers), I-D2's
`DeviceStateTransition` audit event is constructed only in a `#[cfg(test)]`
function, I-V4 has no pin reaper (`expire_pins` is test-only), I-K5's
`check_shred_allowed` is test-only while the live endpoint force-overrides, and
I-L6/I-L11 have no background evaluators.

The remaining rows should be rewritten against real symbols or marked UNBUILT
as they are triaged. Until then, treat them as UNVERIFIED like the rest.

---

## Log invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-L1 (total order within shard) | `kiseki-log` Raft leader | Raft assigns monotonic sequence numbers | — | — |
| I-L2 (durable on majority before ack) | `kiseki-log` Raft commit | openraft commit callback; no ack until majority persist | — | — |
| I-L3 (delta immutable once committed) | `kiseki-log` storage layer | Append-only SSTable format; no mutation API | — | — |
| I-L4 (GC requires all consumers advanced) | `kiseki-log` watermark-advance GC | ConsumerWatermarks checked; min(all watermarks) = GC boundary (deltas with `sequence < boundary` pruned; `== boundary` survives). Enforced at four points: `raft/state_machine.rs` prunes on every applied `AdvanceWatermark` (P3a — replicated, deterministic on all replicas); `raft_shard_store.rs` supervisor watermark round proposes min over EVERY voter's reported hydrator position (any missing voter skips the round); membership-add guard (`OpenRaftLogStore::guard_replica_add` + the `test_cluster.rs` add paths) refuses a NEW replica with `DeltaLogPruned` once boundary > 1 (a fresh replica's hydrator cannot replay pruned history — ADR-040 §D6.3); admin gRPC boundary (`crates/kiseki-server/src/storage_admin.rs` SplitShard/MergeShards) fail-fast-refuses full-replay lifecycle ops with FAILED_PRECONDITION BEFORE the control-plane RecordSplit/RecordMerge mutates topology (no dangling shard group on refusal; the deep gates in `redistribute_upper_half` / `merge::copy_phase` remain as defense in depth). BDD: multi-node-raft.feature "SplitShard on a pruned delta log is refused" via the `/admin/test/shard/{id}/advance-watermark/{pos}` knob. | `shard_kernel::is_consumer_stalled`, `shard_kernel::is_delta_gc_eligible`, `view_pin_kernel::pin_protects_sequence` | — |
| I-L5 (composition visible only after chunks durable) | `kiseki-composition` write path | Finalize step gates visibility; chunks confirmed before delta commit | — | — |
| I-L6 (hard shard ceiling) | `kiseki-log` shard monitor | Background task checks dimensions; triggers SplitShard | `split_merge_kernel::should_split_3d` | **UNBUILT** |
| I-L7 (header/payload structural separation) | `kiseki-log` + `kiseki-crypto` | DeltaHeader + DeltaPayload structs; compaction reads headers only | — | — |
| I-L8 (cross-shard rename = EXDEV) | `kiseki-composition` rename handler | Check source/target shard; return EXDEV if different | `split_merge_kernel::is_cross_shard_exdev` | — |
| I-L9 (inline payload immutable after write) | `kiseki-log` delta storage | inline_threshold_bytes changes apply prospectively only; existing deltas untouched | — | — |
| I-L10 (initial shard topology) | `kiseki-control` namespace creation | **ADR-033.** Two-phase creation: (1) create all N Raft groups, wait for quorum (rollback all on partial failure — ADV-033-1); (2) commit shard map atomically. `Creating` namespace state prevents partial-range coverage. Replaces `crates/kiseki-control/src/namespace.rs:64-67`. | `shard_topology_kernel::compute_initial_shards_u32`, `shard_topology_kernel::key_in_shard_range_u64`, `shard_topology_kernel::resolve_tenant_requested_shards` | — |
| I-L11 (cluster ratio floor split trigger) | `kiseki-control` topology monitor | **ADR-033.** Background evaluator on topology-change events computes `shard_count / active_node_count` per namespace; if < `ratio_floor` (1.5), schedules auto-splits on largest shards until floor satisfied. Reuses I-L6 split mechanism. | `shard_topology_kernel::ratio_floor_satisfied_milli`, `split_merge_kernel::can_merge_adjacent_shards`, `split_merge_kernel::can_merge_post_ratio_milli` | **UNBUILT** |
| I-L12 (best-effort round-robin leader placement) | `kiseki-control` placement engine | **ADR-033.** On shard creation/split/merge: query namespace per-node leader counts, pick minimum, deterministic tie-break on lowest `NodeId`. Replaces `crates/kiseki-log/src/auto_split.rs:107` (leader inheritance bug). | `node_drain_kernel::node_is_voter_replacement_eligible`, `shard_topology_kernel::prefer_leader_candidate` | **UNBUILT** |
| I-L13 (shard merge trigger) | `kiseki-control` merge candidate scanner | **ADR-034.** Periodic background scanner (5-min interval) evaluates adjacent shard pairs: combined utilization < 25% for merge interval (24h) AND post-merge ratio ≥ floor. At most one merge per namespace at a time. | `split_merge_kernel::can_merge_adjacent_shards`, `split_merge_kernel::can_merge_post_ratio_milli`, `split_merge_kernel::combined_under_quarter_ceiling` | **UNBUILT** |
| I-L14 (merge preserves total order) | `kiseki-log` merge protocol | **ADR-034.** Copy-then-cutover: interleave deltas by `hashed_key`; within same key, preserve per-shard sequence order by HLC. Cutover pause < 50ms. `ShardMerged` event records merge HLC for consumer switchover. | `split_merge_kernel::merge_tiebreak_order_code` | — |
| I-L15 (persistent namespace shard map) | `kiseki-control` `NamespaceShardMapStore` + `kiseki-log` `AppendDelta` range check | **ADR-033.** Raft-replicated `NamespaceShardMap` with version counter. Atomic updates on create/split/merge. Gateway and client use pull-on-cache-miss via `GetNamespaceShardMap` RPC (tenant-authorized — ADV-033-9). `AppendDelta` validates `hashed_key ∈ [range_start, range_end)` and rejects with `KeyOutOfRange` (ADV-033-3) — this is the enforcement point that makes stale-cache routing safe. Replaces `crates/kiseki-control/src/namespace.rs:34` and `crates/kiseki-gateway/src/mem_gateway.rs:221`. | `shard_topology_kernel::key_in_shard_range_u64` | — |

## Chunk invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-C1 (chunks immutable) | `kiseki-chunk` write path | No update API; WriteChunk is create-or-dedup only | — | — |
| I-C2 (no GC while refcount > 0) | `kiseki-log` Raft state machine + `cluster_chunk_state` apply path (Phase 16a); follower-ingress decrement forward in `mem_gateway` delete + `AppendForwarder::forward_decrement_chunk_refcount` → `LogService.DecrementChunkRefcount` (#111 delete half) | Refcount lives in the per-shard `cluster_chunk_state[(tenant_id, chunk_id)]` Raft table; ChunkAndDelta / IncrementChunkRefcount / DecrementChunkRefcount transitions are atomic with the composition delta they reference. The decrement is a Raft `client_write` (leader-only): a DELETE served by a non-leader node forwards it to the shard leader instead of dropping it (the pre-2026-06-11 silent-swallow leaked refcounts forever). Local `kiseki-chunk` GC sweep only fires once cluster_chunk_state.refcount hits 0 and the leader has fanned out DeleteFragment to every peer in the placement list. GH #241: a decrement applying BEFORE its chunk's create incorporation (ADR-047 async-ack window) parks in the SM's `pending_chunk_decrements` and drains inside `apply_new_chunks` when the row materializes — refcount 0 + tombstoned at birth, deterministic on every replica (the pre-fix no-op leaked the refcount permanently). | `tenant_policy_kernel::can_gc_chunk_with_hold` | — |
| I-C2b (no GC while retention hold) | `kiseki-chunk` GC process | Check retention_holds list before delete | `key_epoch_dedup_kernel::can_shred_with_compliance`, `tenant_policy_kernel::can_gc_chunk_with_hold` | **UNBUILT** |
| I-C3 (placement per affinity policy) | `kiseki-chunk` placement engine | Pool selection from view descriptor's affinity_pool | `crush_placement_kernel::classify_write_band_code`, `crush_placement_kernel::effective_pool_inline_threshold` | — |
| I-C4 (EC per pool) | `kiseki-chunk` pool config | DurabilityStrategy on AffinityPool; applied at write time | `crush_placement_kernel::can_change_pool_durability` | — |
| I-C5 (pool capacity thresholds) | `kiseki-chunk` placement engine | PoolHealth state machine; per-device-class thresholds; redirect within same class; ENOSPC at Full | — | — |
| I-C6 (EC params immutable per pool) | `kiseki-chunk` pool config | SetPoolDurability applies to new chunks only; existing chunks retain original EC | `crush_placement_kernel::can_change_pool_durability` | — |
| I-C8 (bitmap is ground truth; updates durable before use) | `kiseki-block` bitmap allocator + the device backend that owns persistence | In-memory `BitmapAllocator`; the backend fsyncs bitmap (primary + mirror) with the data write via `device.sync()`. ADR-029 specifies a `device_alloc` WAL instead — built, never called. | `block_alloc_kernel`, `extent_kernel` | **ENFORCED** (see "Verified enforcement status") |

## Device invariants (ADR-024)

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-D1 (auto-repair on device failure) | `kiseki-chunk` repair subsystem (intra-node) + `kiseki-chunk-cluster` fabric fetch fallback (cross-node, Phase 16a) | Device failure event → identify affected chunks → EC reconstruct → re-place. Phase 16a adds: missing local fragment on read → ClusteredChunkStore walks the placement list and calls `GetFragment` on a healthy peer; the chunk is served degraded rather than failing the read. The 16b repair scrub then re-replicates back to a healthy device. | — | — |
| I-D2 (device state transitions audited) | `kiseki-server` device monitor | State change → audit event to cluster audit shard with timestamp, reason, admin | `crush_placement_kernel::device_transition_valid` | **UNBUILT** |
| I-D3 (auto-evacuation on SMART/sectors) | `kiseki-server` device monitor | SMART wear >90% (SSD) or >100 bad sectors (HDD) → background evacuation | — | — |
| I-D4 (EC fragments on distinct devices) | `kiseki-chunk` CRUSH placement | hash(chunk_id, frag_idx) → device; distinct-device constraint enforced | `crush_placement_kernel::can_place_fragments`, `crush_placement_kernel::lift_removed_device_slot` | — |
| I-D5 (RemoveDevice requires evacuated) | `StorageAdminService` RPC handler | Precondition check: reject if device state ≠ Removed | `crush_placement_kernel::can_remove_device_state`, `crush_placement_kernel::device_transition_valid` | **UNBUILT** |

## Composition invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-X1 (composition belongs to one tenant) | `kiseki-composition` create | tenant_id set at creation; immutable | — | — |
| I-X2 (chunks respect dedup policy) | `kiseki-crypto` ChunkId derivation | derive_chunk_id checks DedupPolicy; sha256 or HMAC | `key_epoch_dedup_kernel::dedup_mode_admissible` | — |
| I-X3 (reconstructible from deltas) | `kiseki-log` + `kiseki-composition` | Composition state = replay of shard deltas; no out-of-band state | — | — |

## View invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-V1 (derivable from shards alone) | `kiseki-view` rebuild | rebuild_view replays from position 0; no external deps | `view_pin_kernel::next_view_state_on_advance` | — |
| I-V2 (consistent prefix up to watermark) | `kiseki-view` stream processor | Sequential delta consumption; watermark tracks position | `view_pin_kernel::next_view_state_on_advance`, `view_pin_kernel::next_view_watermark` | — |
| I-V3 (cross-view consistency per protocol) | `kiseki-view` + `kiseki-gateway-*` | ViewDescriptor.consistency enforced by stream processor tick rate | `view_pin_kernel::is_within_staleness_bound` | — |
| I-V4 (MVCC pin TTL) | `kiseki-view` pin manager | Background reaper expires pins past TTL | `view_pin_kernel::clamp_pin_ttl_ms`, `view_pin_kernel::is_pin_expired`, `view_pin_kernel::pin_protects_sequence` | **UNBUILT** |

## Tenant invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-T1 (full tenant isolation) | `kiseki-gateway-*` + `kiseki-client` auth + `kiseki-chunk-cluster` (Phase 16a) | mTLS cert validation; tenant_id checked on every request. Phase 16a adds two layers: (1) the `cluster_chunk_state` Raft table is keyed by `(tenant_id, chunk_id)` so cross-tenant dedup cannot leak refcount inference between tenants; (2) the SAN-role interceptor on `ClusterChunkService` rejects `spiffe://cluster/org/<uuid>` tenant certs with PermissionDenied, blocking the leaked-tenant-cert exfil path. | `tenant_policy_kernel::is_same_tenant_u128` | — |
| I-T2 (quota enforcement) | `kiseki-control/src/policy.rs` + gateway/client | Quota check before write; reject with QuotaExceeded | `tenant_policy_kernel::quota_child_within_parent`, `tenant_policy_kernel::quota_op_admitted` | **UNBUILT** |
| I-T3 (tenant keys not accessible to others) | `kiseki-crypto` + process isolation | Separate processes per tenant (ADR-012); mlock on key material | — | — |
| I-T4 (cluster admin needs approval) | `kiseki-control/src/iam.rs` | AccessRequest workflow; deny by default | `tenant_policy_kernel::access_grant_is_active`, `tenant_policy_kernel::access_request_transition_valid` | — |
| I-T4c (pool mods audited to tenant) | `StorageAdminService` + `kiseki-audit` | Pool modifications logged to affected tenant's audit shard | — | — |

## Encryption invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-K1 (no plaintext at rest) | `kiseki-crypto` encrypt_chunk | Called before any write to disk; no bypass path | — | — |
| I-K2 (no plaintext on wire) | `kiseki-transport` TLS + `kiseki-crypto` | All transport encrypted; chunk data encrypted before send | — | — |
| I-K3 (delta payloads encrypted) | `kiseki-composition` → `kiseki-crypto` | Payload encrypted before AppendDelta; header in clear | — | WIRED (2026-12-16, #332 phase 4-5): `kiseki_composition::sealing::SealedLog` seals every append and intent, `SealedForwarder` every forwarded append, under `kiseki_gateway::delta_codec::Rev2DeltaCodec`; the server builds the composition store, compactor and hydrator on the sealed log (`crates/kiseki-server/src/runtime.rs`). Mutant `verification/mutants/I-K3.patch` killed by `crates/kiseki-composition/tests/sealed_deltas.rs`. A refinement (ρ, I-K3→I-L7), so no obligation row. |
| I-K4 (system enforces without plaintext) | Architecture-wide | System operates on hashed_keys, chunk_ids, refcounts — never decrypts | — | — |
| I-K5 (crypto-shred renders unreadable) | `kiseki-keymanager` crypto_shred | KEK destroyed + invalidation broadcast (ADR-011) | `key_epoch_dedup_kernel::can_shred_with_compliance`, `key_epoch_dedup_kernel::epoch_admissible_in_window`, `tenant_policy_kernel::can_gc_chunk_with_hold` | — |
| I-K6 (rotation preserves old access) | `kiseki-keymanager` epoch mgmt | Old epoch master keys retained during rotation window | `key_epoch_dedup_kernel::epoch_admissible_in_window`, `key_epoch_dedup_kernel::next_rotated_epoch`, `key_epoch_dedup_kernel::rewrap_progress_is_done`, `key_epoch_dedup_kernel::rewrap_ready_for_atomic_switch` | — |
| I-K7 (authenticated encryption) | `kiseki-crypto` AEAD | AES-256-GCM (FIPS); no unauthenticated mode | — | — |
| I-K8 (keys never logged/printed) | `kiseki-crypto` + zeroize | zeroize::Zeroizing wrapper; keys excluded from Debug/Display | — | — |
| I-K9 (compliance floor on staleness) | `kiseki-view` + `kiseki-control/src/policy.rs` | Effective staleness = max(view_pref, compliance_floor) | `tenant_policy_kernel::effective_staleness_ms`, `view_pin_kernel::is_within_staleness_bound` | — |
| I-K10 (chunk ID derivation per policy) | `kiseki-crypto` derive_chunk_id | DedupPolicy enum selects sha256 vs HMAC | `key_epoch_dedup_kernel::dedup_mode_admissible` | — |
| I-K11 (tenant KMS loss = data loss) | `kiseki-keymanager` | No escrow. Documentation in deployment guide. | — | — |
| I-K12 (system key manager HA) | `kiseki-keyserver` binary (`crates/kiseki-keymanager/src/bin/kiseki-keyserver.rs`) | Dedicated Raft group (ADR-007) | — | **PARTIAL** |
| I-K13 (mTLS auth) | `kiseki-transport` + Cluster CA | TLS handshake validates cert chain to Cluster CA | — | — |
| I-K14 (compression off by default) | `kiseki-chunk` + `kiseki-control/src/policy.rs` | Compression flag per tenant; default false; compliance can prohibit | `tenant_policy_kernel::compression_allowed` | — |

## Time invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-T5 (HLC for ordering) | `kiseki-common` HLC impl | All delta timestamps use HLC; no wall-clock ordering decisions | `time_kernel::hlc_tick_logical`, `time_kernel::hlc_tick_phys` | — |
| I-T6 (clock quality reporting) | `kiseki-common` + node health | ClockQuality reported in node heartbeat; Unsync flagged | `time_kernel::classify_skew_code`, `time_kernel::should_refuse_skew_writes` | — |
| I-T7 (intra-shard Raft, cross-shard HLC) | `kiseki-log` + `kiseki-common` | Raft sequence within shard; HLC in delta timestamps for cross-shard | — | — |

## Authentication invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-Auth1 (mTLS on data fabric) | `kiseki-transport` TLS config | Require client cert; validate against Cluster CA | `spiffe_san_kernel::spiffe_domain_and_path_nonempty` | — |
| I-Auth2 (optional tenant IdP) | `kiseki-gateway-*` auth middleware | Second-stage validation if tenant config specifies IdP | — | — |
| I-Auth3 (SPIFFE alternative) | `kiseki-transport` SVID validation | Accept SPIFFE SVIDs as alternative to raw mTLS certs | `spiffe_san_kernel::spiffe_domain_and_path_nonempty` | — |
| I-Auth4 (cluster admin on control network) | **UNBUILT** — no management-network bind exists | gRPC server binds to management network only. Nothing implements this: there is no `admin_addr`, no separate listener bind and no management-network config anywhere in `crates/`. The `kiseki-admin` binary (`kiseki-server/src/bin/kiseki_admin.rs`) is a client, not a separately-bound server. | — (the predicate previously cited here, `tenant_policy_kernel::access_request_transition_valid`, proves access-request state transitions and says nothing about network binding) | — |

## Audit invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-A1 (append-only, immutable) | `kiseki-audit` | Append-only Raft shard; no mutation API | `audit_policy_kernel::next_audit_sequence` | — |
| I-A2 (tenant export coherent) | `kiseki-audit` + `kiseki-server/src/web/admin_extra.rs` | Filter pipeline: tenant events + system event filter | `audit_policy_kernel::include_in_tenant_export` | — |
| I-A3 (cluster admin: tenant-anonymous) | `kiseki-audit` + `kiseki-server/src/web/admin_extra.rs` | Anonymization layer on system metrics export | `audit_policy_kernel::visible_in_cluster_admin_view` | — |
| I-A4 (audit log is GC consumer) | `kiseki-log` + `kiseki-audit` | Audit watermark tracked per tenant audit shard (ADR-009) | `audit_policy_kernel::audit_consumer_allows_delta_gc`, `shard_kernel::is_delta_gc_eligible` | **UNBUILT** |
| I-A6 (tuning changes audited) | `StorageAdminService` | SetTuningParams → TuningParameterChanged event to cluster audit shard | — | **UNBUILT** |

## Operational invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-O1 (shard split doesn't block writes) | `kiseki-log` split handler | Write buffer for new key range during split | — | — |
| I-O2 (compaction never decrypts) | `kiseki-log` compaction | Reads DeltaHeader only; DeltaPayload carried as opaque bytes | `split_merge_kernel::merge_tiebreak_order_code` | — |
| I-O3 (stream processors cache tenant key) | `kiseki-view` stream processor | CachedTenantKey with TTL in stream processor state | — | — |
| I-O4 (client discovery without control plane) | `kiseki-client` + `kiseki-server` discovery responder | Seed-based discovery on data fabric (ADR-008) | — | — |
| I-O5 (compaction trusts hash, explicit reconstruction) | `kiseki-log` compaction + verify command | Normal: merge by hashed_key. Verify: decrypt + re-hash with tenant key | `split_merge_kernel::merge_tiebreak_order_code` | — |
| I-O6 (maintenance mode = read-only) | `kiseki-log` shard state machine | ShardState::Maintenance rejects AppendDelta | `shard_kernel::shard_code_accepts_writes` | — |

## Node lifecycle invariants (ADR-035)

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-N1 (node state machine) | `kiseki-control` node registry + health monitor | **ADR-035.** `NodeRecord` with 5 states `{Active, Degraded, Failed, Draining, Evicted}` stored in control plane Raft group. Automatic: Active↔Degraded (device/SMART/error triggers), Active/Degraded→Failed (heartbeat timeout), Failed→Active (recovery). Operator: *→Draining (`DrainNode`), Draining→Active (`CancelDrain`). Evicted is terminal. RPCs: `DrainNode`, `CancelDrain`, `ListNodes`, `GetNodeStatus`. | `node_drain_kernel::node_accepts_new_leadership`, `node_drain_kernel::node_state_transition_valid` | **PARTIAL** |
| I-N2 (leadership transfer before evict) | `kiseki-control` drain orchestrator + `kiseki-raft` | **ADR-035 §3 Phase 1.** Orchestrator iterates shards led by draining node, calls openraft `trigger_transfer_leader()` to new leader selected per I-L12. Uses existing `kiseki-raft/src/membership.rs` primitives. | `node_drain_kernel::can_evict_draining_node`, `node_drain_kernel::node_accepts_new_leadership` | — |
| I-N3 (voter replacement preserves RF) | `kiseki-control` drain orchestrator + `kiseki-raft` | **ADR-035 §3 Phase 2.** Per shard: AddLearner → catch up → PromoteVoter → RemoveVoter(draining). Voter count is RF+1 during promotion, never below RF. Bounded concurrency per I-SF4. | `node_drain_kernel::can_promote_caught_up_learner`, `node_drain_kernel::node_is_voter_replacement_eligible` | **UNBUILT** |
| I-N4 (drain refused at RF floor) | `kiseki-control` drain validator | **ADR-035 §3 Pre-check.** For every shard, simulate post-drain voter set; reject with `DrainRefused` if any shard cannot find a replacement host. No state change on refusal. | `node_drain_kernel::can_drain_node`, `node_drain_kernel::node_is_voter_replacement_eligible` | — |
| I-N5 (re-replication completes before evict) | `kiseki-control` drain orchestrator | **ADR-035 §3 Phase 3.** `DrainProgress` tracks per-shard completion; Draining → Evicted only when all shards complete. Crash-safe: progress persisted in control plane Raft (§6). | `node_drain_kernel::can_evict_draining_node`, `node_drain_kernel::migration_within_concurrency_cap` | **PARTIAL** |
| I-N6 (audit transitions) | `kiseki-control` + `kiseki-audit` | **ADR-035 §5.** Events: `NodeDrainRequested`, `NodeDrainRefused`, `NodeDrainCancelled`, `NodeLeadershipTransferred`, `NodeVoterReplaced`, `NodeEvicted`. All include admin identity and timestamp. | — | — |
| I-N7 (drain cancellation) | `kiseki-control` drain orchestrator | **ADR-035 §4.** `CancelDrain` RPC: aborts pending replacements, transitions Draining → Active. Completed voter replacements are NOT rolled back (architect confirmed A-N7 — no-rollback is the correct safe behavior). | `node_drain_kernel::node_state_transition_valid` | — |

## Consistency invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-CS1 (CP for writes) | `kiseki-log` Raft | Raft majority required for commit | — | — |
| I-CS2 (bounded staleness for reads) | `kiseki-view` stream processor | Staleness check on materialization tick | `tenant_policy_kernel::effective_staleness_ms`, `view_pin_kernel::is_within_staleness_bound` | — |
| I-CS3 (federated sites eventually consistent) | `kiseki-control/src/federation.rs` | Async replication; no cross-site Raft | — | — |

## Integrity invariants

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-O5 (trust hash, explicit reconstruction) | `kiseki-log` + `kiseki-crypto` | Compaction: hashed_key ordering. Verify: tenant-key-decrypt + re-hash | `split_merge_kernel::merge_tiebreak_order_code` | — |
| I-K11 (tenant KMS loss unrecoverable) | Documentation + audit trail | No code enforcement — by design | — | — |

## Workflow advisory invariants (ADR-020 — architect will refine)

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-WA1 (hints advisory only) | all data-path crates + `kiseki-advisory` | Data-path operations receive `Option<&OperationAdvisory>` (shared type from `kiseki-common`) and use it only for tuning preferences. Property test at Phase 11.5 exit: outcome equivalence with/without the bundle, byte-for-byte on durability/refcount/encryption outputs. | `advisory_policy_kernel::hint_within_capability_bounds` | — |
| I-WA2 (advisory isolated from data path) | `kiseki-advisory` runtime + `kiseki-server` wiring | Separate tokio runtime with own thread pool (ADR-021 §1); separate gRPC listener; `AdvisoryLookup` is a bounded-deadline (≤500 µs) snapshot-read that returns `None` on miss/timeout/unavailable; no data-path Cargo dependency on `kiseki-advisory` enforced by crate layout (ADR-021 §2). | — | — |
| I-WA3 (workflow scoped to workload) | `kiseki-advisory` session manager + mTLS validator | WorkflowSession binds to mTLS peer identity at DeclareWorkflow; every subsequent op checks identity match | — | — |
| I-WA4 (client_id pinned per process) | `kiseki-client` startup + `kiseki-advisory` registrar | client_id = CSPRNG(≥128 bits) generated at process start; registrar binds `(client_id, mTLS identity)` at first use and rejects re-registration or identity-mismatch | — | — |
| I-WA5 (telemetry scoped + k-anonymous) | `kiseki-advisory` telemetry emitter | Ownership check before any metric computation; aggregator applies k-anonymity ≥5 over neighbour workloads before exposure | `telemetry_budget_kernel::effective_k_threshold`, `telemetry_budget_kernel::is_low_k_anonymous`, `telemetry_budget_kernel::select_retry_after_bucket_ms`, `telemetry_budget_kernel::select_telemetry_size_bucket` | **PARTIAL** |
| I-WA6 (telemetry/hint not existence oracle) | `kiseki-advisory` ingress | Ownership check runs before hint/telemetry processing; unauthorized-target and absent-target both return `SCOPE_NOT_FOUND` (application code) mapped to gRPC status `NOT_FOUND` (5); response shape, payload size, and latency are bucketed uniformly (ADR-021 §8); integration test at Phase 11.5 exit compares status-code and latency distributions | `advisory_policy_kernel::uniform_scope_error_code` | — |
| I-WA7 (hint budgets hierarchical) | `kiseki-control/src/policy.rs` + `kiseki-advisory/src/budget.rs` | Policy pipeline computes effective budget = min across levels; budget-exceeded → throttle + audit, local to offending workload | `telemetry_budget_kernel::hint_token_admitted` | — |
| I-WA8 (advisory operations audited, batching allowed) | `kiseki-advisory` → `kiseki-audit` | Lifecycle + policy-violation events emitted per occurrence; `hint-accepted` and `hint-throttled` MAY be batched with per-second per-(workflow_id, reason) sampling guarantee and exact per-second counts preserved | `telemetry_budget_kernel::batched_audit_should_emit` | — |
| I-WA9 (placement server-authoritative) | `kiseki-chunk` placement engine | Hint read as preference only; engine decision ordered: policy > durability > retention > hint | — | — |
| I-WA10 (opaque correlation IDs) | `kiseki-advisory` id generator | ≥128-bit CSPRNG; per-workload namespace; GC on End/TTL; handle treated as capability-reference validated by mTLS every call | `advisory_policy_kernel::workflow_ttl_is_expired` | — |
| I-WA11 (restricted advisory target fields) | `kiseki-advisory` schema + serde | Protobuf schema admits only enums, numeric metrics, and caller-owned opaque references (composition_id, view_id, workflow_id); shard_id, log_position, chunk_id, dedup_hash, node_id, device_id, rack_label are rejected at schema-validation with `forbidden_target_field`; lint rule on proto enforces at compile time | — | — |
| I-WA12 (opt-out with enabled/draining/disabled) | `kiseki-control/src/advisory_policy.rs` + `kiseki-advisory` gate | State machine per scope (org/project/workload, cluster-wide): enabled → draining (reject new Declare, continue existing) → disabled (audit-end active, reject all); all transitions audited; data path unaffected in every state | `advisory_policy_kernel::advisory_opt_out_transition_valid`, `advisory_policy_kernel::advisory_state_allows_declare`, `advisory_policy_kernel::advisory_state_allows_existing_hints` | — |
| I-WA13 (phase monotonic, bounded) | `kiseki-advisory` session manager | phase_id strict-increase check; ring buffer of last-K phases; older phases → aggregate audit summary | `advisory_policy_kernel::phase_advance_is_monotonic`, `advisory_policy_kernel::phase_ring_should_evict` | — |
| I-WA14 (hints don't extend capability) | All data-path crates | Authorisation, quota, and retention checks run before consulting `OperationAdvisory`; the bundle only tunes parameters within the already-authorized outcome space. Enforced by code-review + per-crate property test in Phase 11.5. | `advisory_policy_kernel::hint_within_capability_bounds` | — |
| I-WA15 (no covert channel via latency/size) | `kiseki-advisory` responder | Rejection path emits response after fixed delay bucket; telemetry messages padded to bucketed sizes; property test compares distributions | `advisory_policy_kernel::uniform_scope_error_code`, `telemetry_budget_kernel::select_retry_after_bucket_ms`, `telemetry_budget_kernel::select_telemetry_size_bucket` | — |
| I-WA16 (hint payload size bound) | `kiseki-advisory` ingress | Per-hint schema validator: prefetch-tuple cap from policy (default 4096, max 16384); 4 KiB hard cap for other hint types; oversize → `hint_too_large` + audit | `telemetry_budget_kernel::hint_payload_admissible` | **DIVERGENT** |
| I-WA17 (declare-rate bound) | `kiseki-advisory/src/workflow.rs` + `kiseki-control/src/policy.rs` | Token-bucket rate limiter per `(workload_id)` at default 10/s; exceed → `declare_rate_exceeded` + audit | `telemetry_budget_kernel::workflow_declare_admitted` | — |
| I-WA18 (prospective policy application) | `kiseki-advisory` session manager | Snapshot effective policy at `DeclareWorkflow` into the workflow record; `PhaseAdvance` re-validates against current policy; revocation → `profile_revoked` / `priority_revoked`; active telemetry subscriptions re-evaluated on policy narrowing, terminated with `SUBSCRIPTION_REVOKED` StreamWarning | `advisory_policy_kernel::hint_within_capability_bounds` | — |
| workflow_ref header carriage | `kiseki-server` gRPC interceptor | Binary metadata key `x-kiseki-workflow-ref-bin` (16 bytes); lifted into request-scoped context; data-path protos unchanged (ADR-021 §3.a) | — | — |

## Small-file placement invariants (ADR-030)

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-SF1 (per-shard inline threshold) | `kiseki-log` shard leader + `kiseki-server` control plane | Leader computes threshold = clamp(min(voter_budgets) / file_count, FLOOR, CEILING); stored in ShardConfig; replicated via Raft | — | — |
| I-SF2 (system disk capacity limits) | `kiseki-server` boot + periodic monitor | Boot: detect disk type/capacity via sysfs, compute budget. Periodic: report `NodeMetadataCapacity` via gRPC health. Hard-limit breach → out-of-band gRPC alert to leader (not Raft). Leader commits threshold=FLOOR with 2/3 majority. | `inline_budget_kernel::classify_threshold_reason_code`, `inline_budget_kernel::is_system_disk_hard_breached`, `inline_budget_kernel::is_system_disk_soft_reached`, `inline_budget_kernel::select_threshold_under_disk_pressure` | — |
| I-SF3 (migration catch-up before promote) | `kiseki-log` Raft membership change | `add_learner` → wait until learner's last_applied matches leader's committed index → `change_membership`. Leader checks learner metrics before initiating promotion. | `node_drain_kernel::can_promote_caught_up_learner` | **UNBUILT** |
| I-SF4 (placement rate limiting) | `kiseki-server` control plane / placement policy | Per-shard exponential backoff timer (2h floor, 24h cap). Cluster-wide semaphore: `max(1, num_nodes/10)` concurrent migrations. Timer persisted in control plane state. | `node_drain_kernel::migration_within_concurrency_cap`, `shard_topology_kernel::next_placement_backoff_secs` | — |
| I-SF5 (inline content in Raft, offloaded on apply) | `kiseki-log` state machine `apply()` + `build_snapshot()` | `apply()`: writes payload to the small-object store (`<data_dir>/small/objects/`, or the ADR-049 pointer-resolved `SmallObject` tier path), keeps only header in memory. `build_snapshot()`: reads from that store, includes in snapshot. `install_snapshot()`: writes to that store on target. | — | — |
| I-SF6 (GC covers the small-object store) | `kiseki-log` `truncate_log` + `compact_shard` | When removing a delta referencing inline content, delete the corresponding small-object store entry by chunk_id. Periodic scrub detects orphans. | `split_merge_kernel::can_replay_unpruned_delta_log` | — |
| I-SF7 (Raft inline throughput guard) | `kiseki-log` shard leader write path | Sliding-window rate meter (10s). If inline_write_rate > `RAFT_INLINE_MBPS`, effective threshold drops to FLOOR. Rate check is pre-routing: before deciding inline vs chunk for each write. | `inline_budget_kernel::effective_inline_threshold_under_mbps` | — |

## pNFS invariants (ADR-038)

| Invariant | Intended enforcement point | Mechanism | Proven | Enforced |
|---|---|---|---|---|
| I-PN1 (fh4 MAC + expiry) | `kiseki-gateway` DS request handler | On every DS op: recompute HMAC-SHA256 over `(tenant‖ns‖comp‖stripe‖expiry_ms)` with key `HKDF(master, info=b"kiseki/pnfs-fh/v1")`; constant-time compare against `fh.mac`; check `expiry_ms > now_ms`; failure → `NFS4ERR_BADHANDLE`. | `pnfs_security_kernel::pnfs_fh_valid_on_ds` | **PARTIAL** |
| I-PN2 (DS stateless) | `kiseki-gateway` DS handler design | DS module owns no `RwLock<HashMap>` for opens, locks, layouts, or stateids. Crash recovery is restart-and-resume; tested by killing the DS task mid-flight and asserting client succeeds via fresh-fh4 retry. Audit by structural lint: no `static` mutable state in `pnfs_ds_server.rs`. | — | — |
| I-PN3 (DS plaintext boundary) | `kiseki-gateway` DS → `GatewayOps` | DS handler decodes fh4 → builds `ReadRequest`/`WriteRequest` against `kiseki-gateway::ops::GatewayOps`. The trait already encrypts on write / decrypts on read via `kiseki-composition` → `kiseki-chunk` → `kiseki-crypto`. No DS-side crypto code. | — | — |
| I-PN4 (layout TTL ≤ 5 min) | `kiseki-gateway` `LayoutManagerOps::layout_get` | `expiry_ms = now_ms + layout_ttl_seconds * 1000` stamped into every fh4 in the layout. DS rejects expired fh4s (I-PN1). Layout cache evicts entries older than TTL on read. | `pnfs_security_kernel::effective_nfs_layout_ttl_secs`, `pnfs_security_kernel::layout_cache_hit_valid` | — |
| I-PN5 (recall fires on topology event) | `kiseki-control` event hooks → `kiseki-gateway` | ADR-035 drain transition emits `NodeStateChanged{Drain}` → MDS subscribes via existing event channel and calls `LayoutManagerOps::layout_recall` for each affected composition. ADR-033/034 split/merge events similarly. fh4 MAC key rotation → bulk recall. SLA: 1 sec from event commit to recall send-out. | — | — |
| I-PN6 (layouts respect namespace shard map) | `kiseki-gateway` `LayoutManagerOps::layout_get` | Stripe membership = active nodes from `GetNamespaceShardMap(ns)` (ADR-033). Drained nodes (ADR-035 state machine) are filtered out before stripe assignment. Property test: random topology + drains → no layout includes a drained node. | `pnfs_security_kernel::node_eligible_for_new_layout` | — |
| I-PN7 (TLS default + audited fallback + DS op subset) | `kiseki-gateway` MDS+DS listener config; `kiseki-server` config-load + audit emitter | Both listeners wrap `TcpListener` with `TlsConfig::server_config` (Cluster CA per ADR-009) using the same cert/key/CA bundle already loaded for the gRPC data path. Plaintext bind allowed only if **both** `[security].allow_plaintext_nfs=true` AND `KISEKI_INSECURE_NFS=true` (process-start env). On plaintext: emit `SecurityDowngradeEnabled` audit event each boot, log a STARTUP banner, halve `layout_ttl_seconds` to 60s, refuse start if `tenant_count > 1` for any served namespace. Op dispatcher is a fixed match arm allowing only `EXCHANGE_ID`, `CREATE_SESSION`, `DESTROY_SESSION`, `PUTFH`, `READ`, `WRITE`, `COMMIT`, `GETATTR`; default → `NFS4ERR_NOTSUPP`. | `pnfs_security_kernel::effective_nfs_layout_ttl_secs`, `pnfs_security_kernel::evaluate_nfs_security_outcome`, `pnfs_security_kernel::is_allowed_ds_opcode` | — |
| I-PN8 (layout cache bounded) | `kiseki-gateway` `LayoutManagerOps` impl | HashMap with explicit `max_entries` cap (default 100k). Background sweeper task runs every `sweep_interval_seconds` (default 75s) removing entries with `now_ms > issued_at_ms + ttl_ms`. On capacity, evict smallest `issued_at_ms` entry on insert. Sweeper is single-threaded, no MDS RPC. Property test: 1M random LAYOUTGETs over 1 hour → live-set bounded by cap × 1.1 (10% slack for in-flight inserts). | `pnfs_security_kernel::layout_cache_hit_valid`, `pnfs_security_kernel::layout_segment_covers_request` | — |
| I-PN9 (topology event bus delivery) | `kiseki-control` `TopologyEventBus` + `kiseki-gateway` subscriber | Producers (drain orchestrator, namespace shard map mutator, composition delete handler, key rotation handler) call `bus.emit(event)` **after** their respective control-Raft commit. Single `tokio::sync::broadcast::Sender<TopologyEvent>`, capacity 1024. Gateway subscribes at startup, processes events in a dedicated task. Lag → full layout-cache flush + `pnfs_topology_event_lag_total` counter increment. I-PN4 TTL remains ultimate fallback (test: kill the subscriber task, drain a node, verify recall fires within ≤ TTL). | — | — |

---

## Formal Verification *Coverage* (`verification/` — Anneal MIR + Lean 4.35.0)

> **This section lists proofs, not enforcement.** An Anneal receipt proves a
> theorem about a captured function body; it is silent on whether any
> execution path calls that body. Do not read a row here as evidence that the
> shipped system applies the rule.
>
> Concretely, as of 2026-12-11: of the 145 `pub fn` items across the 21
> `*_kernel.rs` modules, **32 have no caller anywhere** in `crates/*/src`, and
> others are reached only through a wrapper that nothing calls. The orphan set
> is tracked in `verification/kernel-coverage-allow.txt` and gated by
> `verification/kernel-coverage.py`. Several invariants below are proven by a
> kernel whose rule production does not apply — see the verified-status section
> above and the escalation.
>
> The family mapping itself is also known to be imprecise: the 2026-12-11 audit
> found at least 24 claimed invariant IDs that appear in neither the unit's
> `Spec.lean` nor its target `.rs` (worst case: the Native Gateway row claims
> `I-NG1..I-NG17` where the kernel covers a non-contiguous subset). Treat the
> ID ranges below as approximate until re-derived from the specs.

**All 22 invariant families** — and **202 of the 211 individual invariants** (re-measured 2026-12-14; 17 families full, 5 partial; the 9 uncovered are deliberately not mechanized, see `verification/README.md`) — in `specs/invariants.md` have at least one
associated proof, verified via `make verify-lean` (`./verification/verify.sh`)
with **zero duplicated `.rs` files**:

| Invariant Family | Live Production MIR Kernel(s) (`crates/`) | Anneal Unit(s) & Lean 4 Protocol Proof(s) (`verification/`) |
|---|---|---|
| Log (`I-L1`..`I-L15`) | `kiseki-log::{shard_kernel, split_merge_kernel}`, `kiseki-common::inline_budget_kernel`, `kiseki-control::shard_topology_kernel` | `inplace_log_shard_kernel`, `inplace_inline_budget_kernel`, `inplace_shard_topology_kernel`, `inplace_split_merge_kernel`, `protocols/DecoupledAckRaft.lean`, `protocols/TopologyDrainAndMerge.lean` |
| Chunk & Block (`I-C1`..`I-C8`, `I-C2b`) | `kiseki-chunk::{device, crush_placement_kernel}`, `kiseki-block::{extent_kernel, block_alloc_kernel}`, `kiseki-control::tenant_policy_kernel` | `inplace_pool_capacity_thresholds`, `inplace_block_extent_kernel`, `inplace_block_alloc_kernel`, `inplace_crush_placement_kernel`, `inplace_tenant_policy_kernel`, `protocols/ChunkRefcountConvergence.lean` (`protocols/BlockJournalCrash.lean` was retired 2026-12-15: no honest map from an allocation bit to durability, `enforcement-parity.md` Phase 23b) |
| Device (`I-D1`..`I-D5`) | `kiseki-chunk::{device, crush_placement_kernel}` | `inplace_pool_capacity_thresholds`, `inplace_crush_placement_kernel` |
| Composition (`I-X1`..`I-X3`) | `kiseki-control::tenant_policy_kernel`, `kiseki-crypto::key_epoch_dedup_kernel` | `inplace_tenant_policy_kernel`, `inplace_key_epoch_dedup_kernel`, `protocols/HydratorCompactionGap.lean` |
| View (`I-V1`..`I-V4`) | `kiseki-view::view_pin_kernel` | `inplace_view_pin_kernel`, `protocols/HydratorCompactionGap.lean` |
| Tenant (`I-T1`..`I-T4c`) | `kiseki-control::tenant_policy_kernel` | `inplace_tenant_policy_kernel` |
| Encryption & Key Mgmt (`I-K1`..`I-K14`) | `kiseki-crypto::key_epoch_dedup_kernel`, `kiseki-control::tenant_policy_kernel`, `kiseki-common::spiffe_san_kernel` | `inplace_key_epoch_dedup_kernel`, `inplace_tenant_policy_kernel`, `inplace_spiffe_san_kernel` |
| Time (`I-T5`..`I-T7`) | `kiseki-common::time_kernel` | `inplace_time_and_skew_kernel` |
| Authentication (`I-Auth1`..`I-Auth4`) | `kiseki-common::spiffe_san_kernel` | `inplace_spiffe_san_kernel` |
| Audit (`I-A1`..`I-A6`) | `kiseki-audit::audit_policy_kernel`, `kiseki-log::shard_kernel` | `inplace_audit_policy_kernel`, `inplace_log_shard_kernel` |
| Operational (`I-O1`..`I-O6`) | `kiseki-log::{shard_kernel, split_merge_kernel}`, `kiseki-control::tenant_policy_kernel`, `kiseki-client::client_cache_kernel` | `inplace_log_shard_kernel`, `inplace_split_merge_kernel`, `inplace_tenant_policy_kernel`, `inplace_client_cache_kernel`, `protocols/TopologyDrainAndMerge.lean` |
| Node Lifecycle (`I-N1`..`I-N7`) | `kiseki-control::node_drain_kernel` | `inplace_node_drain_kernel`, `protocols/TopologyDrainAndMerge.lean` |
| Consistency (`I-CS1`..`I-CS3`) | `kiseki-view::view_pin_kernel` | `inplace_view_pin_kernel`, `protocols/DecoupledAckRaft.lean` |
| Workflow Advisory (`I-WA1`..`I-WA18`) | `kiseki-advisory::telemetry_budget_kernel`, `kiseki-common::advisory_policy_kernel` | `inplace_advisory_telemetry_budget_kernel`, `inplace_advisory_workflow_policy_kernel` |
| Small-File Placement (`I-SF1`..`I-SF7`) | `kiseki-log::shard_inline_threshold`, `kiseki-common::inline_budget_kernel`, `kiseki-control::{node_drain_kernel, shard_topology_kernel}` | `inplace_shard_inline_threshold`, `inplace_inline_budget_kernel`, `inplace_node_drain_kernel`, `inplace_shard_topology_kernel`, `protocols/TopologyDrainAndMerge.lean` |
| pNFS (`I-PN1`..`I-PN9`) | `kiseki-gateway::pnfs_security_kernel` | `inplace_pnfs_security_kernel`, `protocols/TopologyDrainAndMerge.lean` |
| Native Gateway (`I-NG1`..`I-NG17`) | `kiseki-proto::native_gateway_kernel` | `inplace_native_gateway_kernel`, `protocols/DecoupledAckRaft.lean` |
| Client Cache (`I-CC1`..`I-CC12`) | `kiseki-client::client_cache_kernel` | `inplace_client_cache_kernel` |
| Cross-Cutting, FFI & FUSE (`I-CP1`..`I-CP6`, `I-B1`..`I-B4` (**UNDEFINED** — see `specs/invariants.md` §"Catalogue notes"), `I-FUSE-1`..`I-FUSE-8`) | `kiseki-common::{versioning, spiffe_san_kernel}`, `kiseki-crypto::key_epoch_dedup_kernel`, `kiseki-client::ffi_kernel`, `kiseki-fuse::fuse_safety_kernel` | `inplace_format_versioning`, `inplace_key_epoch_dedup_kernel`, `inplace_spiffe_san_kernel`, `inplace_client_ffi_kernel`, `inplace_fuse_safety_kernel`, `protocols/HydratorCompactionGap.lean` |
