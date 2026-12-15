# Clause (T): shard merge copies no deltas, and split is not atomic

**Status** (2026-12-15): **decided (owner), owed to code** (Phase 24 step 6). Tracked
as GH #338; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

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
