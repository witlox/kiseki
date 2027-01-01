# Clause (R)/(T): shipped reads bypass views

**Status** (2027-01-02): **closed.** GH #337 is closed.

**Earlier status** (2026-12-26): **the lemmas hold on the shipped path**; GH #337 is
still open. `I-V1`, `I-V2`, `I-V3`, `I-V5` and `I-L4` are ENFORCED: the view
is the composition store with its hydrator (D27a), and it is a consumer of the
log. Read pins (`I-V4`) are not built, by the owner's decision (GH #333).
What follows is of 2026-12-15.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (read path, views)
**Severity**: **High** — clause (R) does not hold on any shipped surface.

---

## What is wrong

Every surface calls `InMemoryGateway::read`, which answers from `CompositionStore::get`, not from a view; no view registers as a consumer (which also leaves `I-L4`'s view conjunct unprotected). The analyst found the #226 P4 overlay makes a write visible before its intent quorum (`mem_gateway.rs:3208` before the fan at `:3523`).

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #337):

- `I-V1` — clause (T), verdict UNBUILT
- `I-V2` — clause (R), verdict UNBUILT
- `I-V3` — clause (R), verdict UNBUILT
- `I-V5` — clause (R), verdict UNBUILT
- `I-L4` — clause (I), verdict WIRED

## Which layer is wrong

Code, plus one ADR line. The spec (D5, (R)) and ADR-047 §6 keep intents invisible; ADR-047 Follow-up 4 ("pending-intent resolve") contradicts §6 and should be struck. Analyst recommendation, recorded in the parity file; the owner decides.

## Failing test owed

A scenario that reads an object while its write is not yet acknowledged and requires not-found; and one that reads through a declared view and requires its prefix. Both fail today.

## Decision owed

Whether to gate the overlay on incorporation and route object read-your-writes through `I-V5` (analyst's recommendation), and whether to strike ADR-047 Follow-up 4.
