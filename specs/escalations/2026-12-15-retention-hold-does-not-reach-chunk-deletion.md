# An accepted retention hold does not reach chunk deletion

**Status** (2027-01-02): **partly open.** Holds stop a chunk's removal (I-C2b ENFORCED).
Left: reclaim per namespace is not built, so a hold that was set by hand stops all
reclaim in the cluster.

**Earlier status** (2026-12-18): **resolved for the interim rule** (D28e, ADR-051
rev 2 Alternative C). An accepted hold is now recorded in the
control-plane Raft, and every node's reclaim fence refuses physical
reclaim while any hold exists. The owed real-cluster scenario exists and
its mutant is killed (`I-C2b` row: WIRED). Still open: namespace-precise
reclaim (ADR-051 §1 `released_by`), which binding the proven kernel
needs, and a scenario that runs the orphan scrub under a hold. GH #335.

Earlier status (2026-12-15): open, owed to code (Phase 24 step 6). This
file records the rows, the layer at fault and the decision owed.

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
