# `I-WA5` and `I-CC12`: telemetry and client shred detection are not built

**Status** (2026-12-15): **open, owed to code** (Phase 24 step 6). Tracked
as GH #341; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (advisory / client cache)
**Severity**: Low — the lemmas hold vacuously; nothing shipped violates them.

---

## What is wrong

`subscribe_telemetry` returns unimplemented; the client cache has no shred detection on the shipped path.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #341):

- `I-WA5` — clause (N), verdict UNBUILT
- `I-CC12` — clause (N), verdict UNBUILT

## Which layer is wrong

Code (unbuilt). No layer is wrong; the features do not exist.

## Failing test owed

None until the features exist; a vacuous lemma cannot be falsified.

## Decision owed

Whether these stay out of scope (and are marked unbuilt in the spec index) or are scheduled.
