# `I-N3`: a node drain migrates no shards and replaces no voters

**Status** (2026-12-15): **decided (owner), owed to code** (Phase 24 step 6). Tracked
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

**Decided (owner, 2026-12-15): refuse.** `POST /admin/drains` (and any
other drain entry) answers an error naming the unbuilt execution, until
`execute_drain` has a production caller. Today it records the request and
moves nothing, so an operator can remove a node believing it drained.
Failing test first: a scenario that expects the refusal and no drain
recorded.
