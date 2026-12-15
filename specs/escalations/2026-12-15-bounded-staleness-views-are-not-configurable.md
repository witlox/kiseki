# Bounded-staleness views are not configurable on the shipped path

**Status** (2026-12-15): **open, owed to code** (Phase 24 step 6). Tracked
as GH #334; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (views, ADR-047 read semantics)
**Severity**: Medium — the staleness kernel is called, but only on the one view the server builds.

---

## What is wrong

`MemGateway::read` calls the staleness check, but the server creates only one `ReadYourWrites` view, so no bounded-staleness view exists for the kernel to decide on. `I-K9` rides on the same view configuration.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #334):

- `I-CS2` — clause (R), verdict UNBUILT
- `I-K9` — clause (R), verdict UNBUILT

## Which layer is wrong

Code. The rows are Confirmed; the configuration surface is missing.

## Failing test owed

A scenario that configures a bounded-staleness view and reads past its bound, expecting `StaleView`. Fails today: no such view can be configured.

## Decision owed

How a tenant or operator declares a view's consistency and staleness bound on the shipped server.
