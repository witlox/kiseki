# Clause (T): shard merge copies no deltas, and split is not atomic

**Status** (2026-12-25): **resolved.** The split is built (ADR-033 §3a, I-L17), and the merge too (ADR-034 §2a, I-L14, GH #338). What follows is
the history; the names it cites are gone.

**Status** (2026-12-16): **merge refused in code; merge itself and split
atomicity still owed.** Tracked as GH #338. The owner's refusal decision
is implemented (see "Refusal built" below); the copy and retire phases,
and I-L17's split atomicity, are not. Opened 2026-12-15.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (ADR-033 / ADR-034)
**Severity**: **High** — a merge can lose the truth of the retired shard.

---

## What is wrong

`merge_shards` records the merge through control-plane Raft but the delta copy (`copy_phase`) is called only from a test; nothing proposes `RetireShard`. A split writes two Raft groups non-atomically (see also `2026-12-15-split-writes-two-raft-groups-from-one-leader.md`, decided, owed).

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #338):

- `I-L14` — clause (T), verdict UNBUILT
- `I-L17` — clause (T), verdict UNBUILT
- `I-L16` — clause (O), verdict UNBUILT

## Which layer is wrong

Code. `I-L14`, `I-L16` and `I-L17` are Confirmed.

## Failing test owed

A scenario that writes to both shards, merges, and reads every key from the survivor. Fails today if the retired shard's deltas are not copied.

## Decision owed

Whether merge is disabled on the shipped server until the copy and retire phases are wired.

**Decided (owner, 2026-12-15): refuse.** `MergeShards` answers
`FAILED_PRECONDITION`, naming the unbuilt copy and retire phases, until
both are wired. Today it reports success and copies no deltas. Failing test
first: a scenario that expects the refusal and an unchanged shard map.

## Refusal built (2026-12-16)

`MergeShards` checks its arguments, then answers `FAILED_PRECONDITION`
naming the unbuilt copy and retire phases and GH #338, before it forwards,
reads or writes anything. The gate is the constant
`MERGE_COPY_AND_RETIRE_WIRED` in `crates/kiseki-server/src/storage_admin.rs`;
the admin UI and `kiseki-storage` reach merge only through this RPC.

Red first:

- unit `merge_shards_is_refused_until_copy_and_retire_are_wired` (replaces
  `merge_shards_returns_left_as_merged_id`, which asserted the success);
- scenario `multi-node-raft.feature` "MergeShards is refused until its copy
  and retire phases are wired (GH #338)", which replaces the round-trip
  scenario that asserted success. It failed with "MergeShards reported
  success … though its copy and retire phases are not wired", and now passes
  8/8: the refusal, then both halves of the split still listed.

`docs/develop/grpc.md` says merge is refused. The obligation rows stay UNBUILT:
refusing merge enforces none of them.
