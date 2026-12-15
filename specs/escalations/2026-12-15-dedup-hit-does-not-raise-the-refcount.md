# `I-C2`: a dedup hit does not raise the cluster refcount

**Status** (2026-12-15): **open, owed to code** (Phase 24 step 6). Tracked
as GH #343; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: implementer (gateway write path / chunk refcount)
**Severity**: **Critical** — deleting one of two identical objects schedules the other's data for deletion.

---

## What is wrong

Two identical 1 MiB PUTs dedup to one chunk with cluster refcount 1, not 2; deleting one key drops it to 0 and tombstones the chunk the other key still references. `increment_chunk_refcount` has no production caller. Reproduced on a real cluster.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #343):

- `I-C2` — clause (I), verdict UNBUILT

## Which layer is wrong

Code. `I-C2` is Confirmed.

## Failing test owed

**Exists:** `chunk-storage.feature` "A chunk still referenced by another key is not tombstoned (I-C2)", `@deferred-feature` until fixed.

## Decision owed

None: a bugfix. Also check identical content across tenants and the multipart path.
