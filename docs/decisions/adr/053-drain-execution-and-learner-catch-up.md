# ADR-053: Drain execution — production membership adapter + learner catch-up (I-N1..I-N7)

**Status**: Proposed.
**Date**: 2026-12-11.
**Deciders**: Architect. Adversarial review required before implementation.
**Context**: ADR-035 (node drain protocol — this ADR implements its §3),
ADR-033 (shard topology), ADR-037 (per-shard Raft), ADR-041 (multiplexed Raft
transport), I-N1..I-N7, I-SF3/I-SF4 (RF floor, migration cap), I-CS1 (no-loss
floor). Raised by the 2026-12-11 boundary audit: escalation finding B4.

---

## Problem

**Drain steers traffic but does not move data.** An operator drains a node,
sees it marked `Draining`, watches clients stop using it — and the node still
holds its only copies and still counts toward Raft quorum.

What `request_drain` genuinely does (verified 2026-12-11): the I-N4 RF-floor
precheck, the state transition, the `DrainRequested` audit event, and
`TopologyEvent::NodeDraining` — which *does* steer native clients away
(`kiseki-client/src/native/edge_selector.rs`) and recall pNFS layouts
(`kiseki-gateway/src/pnfs.rs:978` `RecallReason::NodeDraining`).

What it does not do:

| Method | Production callers |
|---|---|
| `register_node`, `snapshot`, `state`, `request_drain`, `cancel_drain` | yes (5 methods) |
| `execute_drain`, `drive_voter_replacements`, `resync_from_raft`, `record_voter_replaced` | **none** |

And `RaftMembershipAdapter` (`kiseki-common/src/raft_adapter.rs:39`) has **no
production implementation** — only `CapturingAdapter` (`#[cfg(test)]`) and
`RaftTestCluster` — despite its own module doc stating *"`kiseki-raft` for the
production implementation"*.

So the proven rule `can_promote_caught_up_learner(applied, committed)`
(`node_drain_kernel.rs:91`) is an orphan guarding a path that never runs. Its
absence is **not** currently exploitable, which corrects the severity in the
original audit finding — but the subsystem it belongs to is missing, which is
worse.

Two secondary findings, both material:

1. **`POST /api/drain` previously returned `200 {"status":"ok"}`** — an
   operator could decommission hardware on that basis. Now returns `202` with
   explicit `performed` / `not_performed` (commit `aea1ca2`). That is a
   mitigation, not a fix.
2. **The BDD scenario "Drain completes with full re-replication (I-N3, I-N5)"
   does not exercise re-replication.** Its step
   (`steps/drain_raft.rs:568`) calls `record_voter_replaced` itself in a loop
   and then asserts the resulting state. The test performs the action it
   claims to verify, which is why the gap went unnoticed through 321
   scenarios. **Tested ≠ exercised.**

## Decision

**Implement drain execution, with the catch-up gate as part of it — not before
it.**

1. **`RaftMembershipAdapter` gains a catch-up query.** Today it exposes
   `add_learner` / `replace_voter` / `voter_ids` and has no way to observe
   whether a learner has caught up — yet `add_learner`'s own doc says "so it
   can catch up before being promoted". Add:

   ```rust
   /// Replication progress for `node` on the current shard, as known to the
   /// leader: (last_applied, leader_committed). Used to gate promotion.
   fn replication_progress(&self, node: NodeId)
       -> MembershipFuture<'_, (u64, u64)>;
   ```

   The data exists: openraft tracks `committed` (`kiseki-raft/src/log_store.rs:122`
   `save_committed`) and exposes per-node replication progress via `metrics()`.

2. **A production adapter lands in `kiseki-raft`**, as the module doc already
   promises, driving the real `RaftShardStore` membership calls.

3. **`drive_voter_replacements` waits on the proven predicate** before each
   `replace_voter`, polling `replication_progress` until
   `can_promote_caught_up_learner(applied, committed)` holds or a bounded
   timeout expires — on timeout, abort the drain rather than promote. This is
   the point at which the orphaned proof gains a caller.

4. **The HTTP drain endpoint calls `execute_drain`**, so the operator-facing
   action performs the protocol rather than only recording intent. The `202`
   response body is then updated to reflect what actually ran.

5. **Fix the BDD scenarios before the code.** The two self-driving steps must
   assert on observable artefacts a stub would not produce — voter sets read
   back from the adapter, fragment counts on the replacement node — not on
   state the step wrote itself. Per project protocol these go red first.

## Alternatives considered

**A. Pre-wire the catch-up guard now, leave drain unimplemented.** Tempting
(it is a small diff) and **rejected**: it adds a correctness gate to a dead
path, and the rule would then read as "reachable" in
`verification/kernel-coverage.py` depth-1 while still never executing —
manufacturing exactly the false coverage signal the 2026-12-11 audit exists to
eliminate.

**B. Make `request_drain` fail closed until execution exists.** Honest, and
it removes the decommission trap outright. Rejected as the primary answer
because it also removes the traffic-steering and layout-recall that genuinely
work and are operationally useful. The `202` disclosure (already landed) gets
most of the safety at none of the cost. Revisit if an operator is misled
despite it.

**C. Drain by removing the voter and letting Raft re-replicate.** Simpler — no
learner, no catch-up. Rejected: it drops below the RF floor during
re-replication, violating I-N4/I-SF3 and I-CS1. ADR-035 §3's
promote-then-remove ordering exists precisely to avoid this.

**D. Manual runbook: operator drains, then separately triggers migration.**
Rejected: the ordering is a correctness requirement, not an operational
preference. A human sequencing it wrongly loses data.

## Consequences

**Positive.** I-N1/I-N3/I-N5/I-SF3 become enforced. Drain becomes a real
operation. `can_promote_caught_up_learner` gains a legitimate caller. The
`RaftMembershipAdapter` doc stops describing an implementation that does not
exist.

**Negative.** This is the largest of the four gaps: a new production adapter, a
trait change with two existing implementors to update, a polling wait with
timeout semantics, and shard migration itself (which this ADR does **not**
specify — `drive_voter_replacements` moves voter slots, not fragments; data
movement needs its own design, possibly ADR-054). Drain becomes long-running
and needs progress reporting and cancellation mid-flight, which interacts with
`cancel_drain`'s existing "already-completed replacements stay where they are"
semantics (ADR-035 §4).

**Neutral.** B4's severity drops from "acked writes can be lost" to "the
subsystem is absent", since the unguarded promotion is unreachable. The
hazard is operational (decommissioning a node that still holds data), not a
silent durability bug.

## Open questions

1. Does `replication_progress` belong on the membership adapter, or is a
   separate `RaftObservability` trait cleaner? The former keeps the drain
   orchestrator's dependency surface to one trait.
2. Shard/fragment migration — same ADR or a follow-up? Voter replacement
   without data movement leaves the drained node holding fragments.
3. Catch-up timeout: abort the drain, or proceed with an explicit operator
   override? Proceeding re-introduces exactly the risk the gate prevents.
4. Is drain state in control-plane Raft or an in-process mutex? Today it is
   the latter (`node_lifecycle.inner`), so drain state is lost on restart and
   is not cluster-visible — which the audit flagged separately under I-N1/I-N5.

## Spec references

- `specs/invariants.md` — I-N1..I-N7, I-SF3, I-SF4, I-CS1
- `specs/architecture/adr/035-node-lifecycle-drain.md` — the protocol this implements
- `specs/escalations/2026-12-11-proven-rules-not-enforced.md` — B4
- `verification/inplace_node_drain_kernel/`,
  `verification/protocols/TopologyDrainAndMerge.lean` — the proofs
- `specs/architecture/enforcement-map.md` — I-N3/I-SF3 UNBUILT, I-N1/I-N5 PARTIAL
