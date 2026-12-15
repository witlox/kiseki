# An accepted retention hold does not reach chunk deletion

**Status** (2026-12-15): **open, owed to code** (Phase 24 step 6). Tracked
as GH #335; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: implementer (chunk GC / control plane)
**Severity**: **High** — data under legal hold can be deleted.

---

## What is wrong

`ControlService.SetRetentionHold` is served and returns OK, but the hold is not consulted on the chunk deletion path (tombstone → orphan scrub). By reading; not reproduced.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #335):

- `I-C2b` — clause (I), verdict UNBUILT

## Which layer is wrong

Code. `I-C2b` is Confirmed.

## Failing test owed

A real-cluster scenario: set a hold, delete the object, run the scrub, and require the chunk to survive. Owed before the fix.

## Decision owed

None beyond scheduling: the rule is settled; the wiring is missing.
