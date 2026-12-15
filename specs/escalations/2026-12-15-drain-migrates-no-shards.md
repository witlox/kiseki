# `I-N3`: a node drain migrates no shards and replaces no voters

**Status** (2026-12-15): **open, owed to code** (Phase 24 step 6). Tracked
as GH #342; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (node lifecycle, ADR-054)
**Severity**: **High** — draining a node can drop a shard below quorum.

---

## What is wrong

`POST /admin/drains` reaches `request_drain`, but `execute_drain` is called only from tests; no voter replacement runs.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #342):

- `I-N3` — clause (D), verdict UNBUILT

## Which layer is wrong

Code. `I-N3` is Confirmed.

## Failing test owed

A scenario that drains a node holding a shard replica and requires the shard to keep a quorum and stay writable. Fails today.

## Decision owed

Whether drain is refused on the shipped server until execution is wired.
