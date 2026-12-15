# Clause (R)/(T): shipped reads bypass views

**Status** (2026-12-15): **open, owed to code** (Phase 24 step 6). Tracked
as GH #337; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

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
