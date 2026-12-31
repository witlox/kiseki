# SplitShard writes two Raft groups but runs where only one is led

**Status** (2026-12-26): **closed**, for the split and the merge (GH #338).
Neither writes two groups from one node. A split is decided in the source
shard's log, and the new shard takes its state from there; a merge is a cut in
one log and then a join in the other. The control plane reserves each before
and records it after (ADR-033 §3a, ADR-034 §2a, `I-L17`, `I-L14`). What
follows is older.

(2026-12-15): **routing fixed; ordering and rollback open.**
Option 1 is built (below, "Built in Phase 24 step 0"): SplitShard and
MergeShards run on the leader of the shard they rewrite, and the one
control-plane write is forwarded through the new internal
`SubmitControlCommand`. The scenario that separates the two leaders fails
before the change and passes after it. Still open: ordering, rollback,
merge's remote Retiring write, forwarding under mTLS, and the boot-time
inventory gap (fact 2). Earlier status, kept: **decided, owed to code.**
The owner took option 1 with its two constraints. Earlier still: **open (architect).** The silent half is fixed:
a failed per-shard write now fails the split instead of reporting success.
Choosing which node runs a split, and how the other group's write reaches
its leader, is owed. Until that is decided, SplitShard and MergeShards
**fail** whenever the control-plane leader does not also lead the source
shard. Clauses: (O) for the split itself; ADR-033 §5a admission.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, step 0: Tier 2 runs 1–2)
**To**: architect (ADR-033 §4, split protocol)
**Severity**: **High**, a data-placement defect. The fixed half silently
disabled ADV-033-3's range check for half of a split shard's key space.

---

## What was run

- `multi-node-raft.feature:554` ("A split's new shard is enumerable and
  the boundary is the true midpoint") **failed in 3 of 5 full Tier 2
  runs** (2026-12-13 ×1, 2026-12-15 ×2) and **passed in every isolated
  run**.
- In the failing runs the new shard reported the correct start, while the
  source still reported its pre-split end. A 10 s wait for node-1 to
  converge did not change that.
- Run 2's node logs (`KISEKI_HARNESS_LOG_DIR`) show the cause, on node-2,
  the node that served the forwarded SplitShard:

      set_shard_range_blocking: Raft write failed error=leader unavailable: ShardId(…0001)
      set_shard_range_blocking: Raft write failed error=leader unavailable: ShardId(edccde4d-…)

- `kiseki-log` `raft_shard_store::tests::split_fails_when_the_source_range_write_fails`
  reproduces it with no cluster: a source with a Raft group but no leader.
  Before the fix, `split_shard` returned `Ok`.

## The defect

`StorageAdminService::split_shard` forwards to the **control-plane**
leader, because `RecordSplit` needs a control-plane `client_write`. That
node then calls `RaftShardStore::split_shard`, which writes to the
**source shard's** group (state to Splitting, range, state to Healthy) and
the new shard's group (range, redistributed deltas). Those writes succeed
only if this node also leads those groups:

- in a fresh cluster, node-1 leads everything, so the split passes;
- after leadership moves, as it does in the full suite, it fails.

`set_shard_range_blocking` and `set_shard_state_blocking` logged a failed
write and returned `Ok`. So SplitShard answered success while the source
kept `[start, end)`, overlapping the new `[mid, end)`.

**ADR-033 §5a** makes the shard's own range the admission check (ADV-033-3):

> `AppendDelta` MUST reject deltas whose `hashed_key` is outside the
> shard's `[range_start, range_end)`.

A source that keeps its full range admits upper-half keys from stale
gateway caches. Reads routed by the updated map go to the new shard and
never see those keys: silent misplacement, the outcome §5a exists to
prevent. `MergeShards` had the same swallowing.

## Fixed here

- Both helpers return the Raft error. `split_shard` and `merge_shards`
  propagate it, as the store's own comment had already claimed they did.
- The two sync trait methods with no error channel (`update_shard_range`,
  `set_shard_state`) log it at their call sites.

## Owed (architect)

ADR-033 §4 lists what a split does but not **where it runs**. A split
needs writes in two groups whose leaders differ in general. Candidates,
none chosen here:

1. **Run on the source shard's leader, and forward the control-plane
   write.** This needs a way to submit a `ControlCommand` from a
   non-leader, such as an RPC on the existing ControlService.
2. **Run on the control-plane leader, and forward the source-side steps**
   to the source shard's leader through a new admin RPC (or a flag on
   SplitShard).
3. **Move source-shard leadership to the control-plane leader first.**
   openraft's `trigger().transfer_leader` must be called on the current
   leader, so this too needs an RPC to it.

Also owed, whichever is chosen:

- **Ordering.** `RecordSplit` commits (step 1) before the source-side
  writes (step 3). When step 3 fails, the control-plane map already says
  "split" while the source holds its full range.
- **Rollback.** A failure after the source is set to `Splitting` leaves it
  in `Splitting`; nothing is rolled back.

Neither ordering nor rollback is specified.

## Trade-off evaluation (2026-12-15, architect analysis)

Facts the evaluation rests on, all read or run:

1. **The log layer cannot forward a per-shard write.**
   `append_delta_with_forwarding` only turns openraft's `ForwardToLeader`
   into `LogError::ForwardToLeader { leader }`, and the caller (the
   ADR-042 §4 gateway proxy) redials. No range or state write has any
   forward path.
2. **The control plane cannot take a write from a non-leader.**
   ControlService has no submit RPC. Run 3's node logs show **25 of 28
   node boots** failing ADR-049 phase 5a's `UpsertNodeInventory` with
   `has to forward request to: None`, logged as "non-fatal". The same gap
   silently drops most nodes' inventory, so it is wider than split.
3. **Redistribution reads and writes.** It reads the source's deltas (a
   consistent read wants the source's leader) and appends them to the new
   shard (a write wants the new shard's leader). Today the new shard is
   initialized on whichever node serves SplitShard.
4. **ADR-033 §2 places only a new shard's initial leader** ("fewest
   leaders for that namespace"), and permits drift. That placement engine
   is unbuilt (see `2026-12-12-split-midpoint-carry-loss…`); the code puts
   the new leader on the serving node.
5. **Merge crosses groups too:** it writes the target's range and the
   source's state.

| | 1. Run on the source leader, forward the control write | 2. Run on the control leader, forward the shard steps | 3. Move the source's leadership to the control leader |
|---|---|---|---|
| New interface | One internal "submit control command" RPC | A shard-side admin RPC, or a phase flag on SplitShard | An RPC to the current leader to call `transfer_leader` |
| Per-shard writes | All local: source and new shard on one node | Remote; redistribution then appends to a new shard led elsewhere, unless the new shard is also initialized on the source leader | Local after the transfer |
| Consistent source read | Yes, on the leader | Only if forwarded | Yes, after the transfer |
| Merge | Run on the target leader; the source's Retiring write is still remote | Two remote groups | Two transfers |
| Fixes the boot-time inventory gap (fact 2) | **Yes, the same RPC** | No | No |
| Cost to availability | None | None | A leadership change on a live shard, an election under load, and leaders piling onto the control leader |
| Main risk | One RPC that submits any control command must admit only node (fabric) certificates, never a tenant's | More cross-node hops, and a partial split if a hop fails | Transfer and election can fail or flap |

**Recommendation: option 1, with two constraints.**
- The RPC admits only `spiffe://cluster/fabric/node-*` callers and is
  never mounted without the SAN interceptor under mTLS. LogService's
  missing admission (the Phase 24 lead) is exactly the hazard to avoid.
- A split initializes the new shard on the source's leader. Leader
  placement (§2) remains a separate, already-escalated gap.

Merge's one remote write (the source becoming Retiring) can be driven by
the `RecordMerge` apply hook on whichever node leads the source, using the
hook path that already fires on every node.

**Still undecided under any option:** ordering and rollback. RecordSplit
commits before the source-side steps; a failure partway leaves the map and
the shard disagreeing.

## Built in Phase 24 step 0 (2026-12-15)

Failing test first: `multi-node-raft.feature`, "SplitShard succeeds when
the source shard's leader does not lead the control plane (ADR-033 §4)".
It runs on a 3-node cluster of its own and moves the bootstrap shard's
Raft leadership off the control-plane leader through a test-only knob
(`POST /admin/test/shard/{id}/transfer-leader/{node}`, openraft
`trigger().transfer_leader`, behind `KISEKI_TEST_KNOBS`). Before the change
it failed at SplitShard with `Internal: split: source rebalance: leader
unavailable`; after it, 7/7 steps pass.

What changed (`crates/kiseki-server/src/storage_admin.rs`):

- `SplitShard` forwards to the **source shard's** leader
  (`forward_split_to_source_leader`), `MergeShards` to the **surviving**
  shard's leader. A forwarded request carries `x-kiseki-admin-forwarded`
  and is never forwarded a second time.
- `RecordSplit` / `RecordMerge` go through `submit_control`: a local
  `submit` when this node leads the control plane, otherwise the leader's
  `SubmitControlCommand`, retried across leader changes for 15 s.
- `SubmitControlCommand` (storage_admin.proto; ADR-025 amended, 27 RPCs)
  runs only on the control-plane leader. Under TLS it admits only fabric
  node certificates, checked with `kiseki_chunk_cluster::verify_fabric_san`.
- Constraint 2 holds by construction: `RecordSplit`'s `new_leader` is the
  serving node, which is now the source's leader.
- It replaced the control-leader forwarders and `submit_with_leader_retry`.

*Amended 2026-12-31:* `SplitShard` is not forwarded to the source shard's leader any more. With TLS it could not be: it went on under a node's
certificate, which is no admin's. The node that is asked reserves the split itself and names the source's leader and voters, and the control
plane's leader compares them with its own replica of the source (ADR-025 D41, ADR-034 §2b).

Checks run: the new scenario; the five `SplitShard` scenarios and "A
split's new shard is enumerable…" in `multi-node-raft.feature`; all 20
`storage-admin.feature` scenarios; `make` (Tier 1 2,738 + 120, 251 smoke
scenarios, all gates). Built from the working tree, which includes the
owner's GH #192 WIP in `runtime.rs` and `cluster_control/store.rs`.

Still owed, none of it touched here:

- **Ordering and rollback**, unchanged: RecordSplit still commits before
  the source-side steps, and a failure after `Splitting` is not rolled back.
- **Merge's remote write.** When the retired shard is led elsewhere, its
  Retiring write is still remote. The recommended `RecordMerge` apply-hook
  path is not built.
- **Forwarding under mTLS.** `open_admin_channel` dials `http://`, as the
  old forwarders did; on a TLS data port every forward fails. Pre-existing,
  now on the path of every split whose source is led elsewhere.
- **Plaintext posture.** With no TLS, `SubmitControlCommand` admits any
  caller, like every other admin RPC; it is strictly more powerful than
  they are, since it commits any `ControlCommand`.
- **Fact 2 (boot inventory).** The same RPC could carry phase 5a's
  `UpsertNodeInventory`; that call site is in `runtime.rs` (owner WIP) and
  was not changed.

## Effect on Phase 24

Tier 2 cannot be green while `:554` depends on which node leads. The
scenario is **not** tagged `@flaky`: it fails because of this defect.
