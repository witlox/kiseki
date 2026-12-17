# `I-C2`: a dedup hit does not raise the cluster refcount

**Status** (2026-12-17): **closed.** Fixed in code (Phase 24 step 6,
`86b232a4`); GH #343 closed after the `@lemma:I-C2` scenario passed in
Tier 2 on #378. The edges under "Not covered by this fix" stay open and are carried by
Phase 28. The state machine now counts a Create's references; see
"Fix" below. Opened 2026-12-15.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: implementer (gateway write path / chunk refcount)
**Severity**: **Critical** — deleting one of two identical objects schedules the other's data for deletion.

---

## What is wrong

Two identical 1 MiB PUTs dedup to one chunk with cluster refcount 1, not 2; deleting one key drops it to 0 and tombstones the chunk the other key still references. `increment_chunk_refcount` has no production caller. Reproduced on a real cluster.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #343):

- `I-C2` — clause (I), verdict WIRED (2026-12-16; was UNBUILT), mutant killed

## Which layer is wrong

Code. `I-C2` is Confirmed.

## Failing test owed

**Exists:** `chunk-storage.feature` "A chunk still referenced by another key is not tombstoned (I-C2)". It was `@deferred-feature` until the fix; it now runs.

## Decision owed

None: a bugfix. Also check identical content across tenants and the multipart path.

## Fix (2026-12-16)

`ShardSmInner::apply_chunk_refs` (`crates/kiseki-log/src/raft/state_machine.rs`)
replaces `apply_new_chunks` and runs on all three apply paths: `AppendDelta`
(the path a dedup hit takes), `ChunkAndDelta` and `IncorporateIntent(s)`. A
Create adds one reference per entry in `chunk_refs`, duplicates included,
matching the delete side's per-entry decrement. A row the delta seeds
starts at its occurrence count less parked decrements; an existing row gains
the count. This also covers two nodes writing the same new chunk at once:
each sends it in `new_chunks`, and the second apply used to leave the row at
1. `increment_chunk_refcount` still has no production caller and is not
needed.

Tests:

- unit: `create_counts_every_chunk_reference_on_every_apply_path` and
  `seeded_row_counts_occurrences_less_parked_decrements`, both red before
  the fix (a dedup hit left refcount 1 where 2 was owed; a doubled
  reference with one parked delete seeded 0 where 1 was owed);
- scenario: `chunk-storage.feature` "A chunk still referenced by another key
  is not tombstoned (I-C2)", un-parked, 8/8 steps on a 3-node cluster.

Not covered by this fix, still owed:

- **Cross-tenant identical content.** Rows are keyed by (tenant, chunk), so
  two tenants sharing a global-hash chunk each hold their own row. Not
  tested.
- **Multipart** goes through the same Create delta and so the same count.
  Not tested end to end.
- **A Create that references a tombstoned row** revives it, as
  `IncrementChunkRefcount` does, but the tombstone may already have fanned
  out `DeleteFragment`. The apply now logs a warning; the race is open.
- **Overwriting a key without deleting it** adds references and releases
  none, so the old chunks leak rather than being reclaimed. Not checked
  whether the overwrite path decrements.
