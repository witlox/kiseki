# SplitShard writes two Raft groups but runs where only one is led

**Status** (2026-12-15): **open (architect).** The silent half is fixed:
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

## Effect on Phase 24

Tier 2 cannot be green while `:554` depends on which node leads. The
scenario is **not** tagged `@flaky`: it fails because of this defect.
