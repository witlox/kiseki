# `I-N3`: a node drain migrates no shards and replaces no voters

**Status** (2026-12-16): **drain refused in code; drain execution still
owed.** Tracked as GH #342. The owner's refusal decision is implemented
(see "Refusal built" below). Opened 2026-12-15.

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

## Refusal built (2026-12-16)

`POST /admin/drains` (the only production drain entry; `kiseki-admin drain`
calls it) answers `409` naming `execute_drain` and GH #342, before it reads
the orchestrator. Nothing is recorded. The gate is the constant
`DRAIN_EXECUTION_WIRED` in `crates/kiseki-server/src/web/admin_extra.rs`.

**Correction to "What is wrong", found building the test.** On the shipped
server the request never reached a recorded drain: production registers no
nodes with the `DrainOrchestrator` (`register_node` has no production
caller), so `request_drain` returned `UnknownNode` and every drain failed
with `409 {"error":"unknown node: NodeId(3)"}`, observed on a real 3-node
cluster. "Records the request and moves nothing" held only where tests
register nodes. The outcome was already a refusal, for the wrong reason;
the docs, which said a drain steers clients away, were wrong for the
shipped server.

Red first:

- unit `web::api::ui_router_auth_tests::drain_is_refused_until_execution_is_wired`
  (orchestrator with nodes registered): got `202` and the node `Draining`;
- scenario `multi-node-raft.feature` "A node drain is refused until drain
  execution is wired (GH #342)": got the `unknown node` refusal. Both green
  after; the scenario 6/6.

Docs updated: `docs/admin/cluster-management.md` (Drain, Removing a node,
Rolling upgrades) and `docs/api/cli.md`.

Owed before `DRAIN_EXECUTION_WIRED` may be set: a production caller of
`execute_drain`, a production `RaftMembershipAdapter`, and production
registration of the cluster's nodes with the orchestrator.
