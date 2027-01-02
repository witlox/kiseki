# ADR-035: Node Lifecycle and Drain Protocol

**Status**: Accepted
**Date**: 2026-04-25
**Deciders**: Architect + domain expert
**Adversarial review**: 2026-04-25 (10 findings across ADR-033/034/035: 3H 6M 1L, all resolved)
**Context**: ADR-026 (Raft topology), ADR-033 (persistent shard map),
I-N1..I-N7, I-SF4 (migration concurrency cap), F-O4, F-O5

## Problem

Kiseki has no node lifecycle management. The Raft membership primitives
exist (`AddLearner`, `PromoteVoter`, `RemoveVoter` in `kiseki-raft/
src/membership.rs`) but there is no orchestration layer that:

1. Tracks node state (Active, Draining, Evicted)
2. Coordinates leadership transfer off a retiring node
3. Replaces voters on a draining node's shards with new voters on
   surviving nodes
4. Enforces RF=3 at every intermediate state
5. Refuses unsafe drains (would violate RF)
6. Supports cancellation of in-progress drains

Without this, hardware retirement or node replacement requires manual
Raft membership manipulation — error-prone and undocumented.

## Decision

### 1. Node state machine (I-N1)

Five states covering the full node lifecycle: onboarding, steady state,
degradation, unplanned failure, and operator-initiated offboarding.

```
                    automatic               automatic
        ┌──────── (resolved) ◄──────── (heartbeat timeout) ◄────┐
        │                                                        │
        ▼         automatic              automatic               │
     Active ──────────────► Degraded ────────────► Failed         │
        │                      │                     │            │
        │ operator             │ operator            │ operator   │
        │ DrainNode            │ DrainNode            │ DrainNode  │
        │                      │                     │            │
        └──────────┬───────────┘                     │            │
                   ▼                                 │            │
               Draining ◄───────────────────────────┘            │
                   │                                              │
        ┌──────────┼──────────────────────┐                      │
        │ cancel   │ all shards done      │                      │
        ▼          ▼                      │                      │
     Active     Evicted (TERMINAL)        │                      │
                                          │                      │
     Active ◄─── (node recovers) ─── Failed ─────────────────────┘
```

| State | Meaning | Serves traffic? | New shard assignments? |
|-------|---------|-----------------|------------------------|
| Active | Healthy, fully operational | Yes | Yes |
| Degraded | Partial device failures, SMART warnings, high error rate — still reachable | Yes (reduced capacity) | No (except as drain replacement target — ADV-035-10) |
| Failed | Unreachable (heartbeat timeout, crash, network partition) | No | No |
| Draining | Operator-initiated graceful removal | Yes (existing shards only) | No |
| Evicted | Terminal — removed from all Raft groups | No | No |

#### Transitions

| From | To | Trigger | Reversible? |
|------|----|---------|-------------|
| (new) | Active | Node joins cluster, registers with control plane (how: amendment of 2027-01-02, not built) | No |
| Active | Degraded | Automatic: device failure count > threshold, SMART warning, sustained high error rate | Yes |
| Degraded | Active | Automatic: all degradation conditions clear (devices repaired/evacuated, error rate normal) | — |
| Active | Failed | Automatic: heartbeat timeout (configurable, default 30s) | Yes |
| Degraded | Failed | Automatic: heartbeat timeout while degraded | Yes |
| Failed | Active | Automatic: node recovers, heartbeat resumes, Raft log catches up | — |
| Active | Draining | Operator: `DrainNode(X)` after I-N4 pre-check | Yes (cancel) |
| Degraded | Draining | Operator: `DrainNode(X)` — degraded nodes are drain candidates | Yes (cancel) |
| Failed | Draining | Operator: `DrainNode(X)` — operator decides node is not coming back | Yes (cancel) |
| Draining | Active | Operator: `CancelDrain(X)` (I-N7) | — |
| Draining | Evicted | Automatic: all voter replacements complete | No |

#### Degraded detection

A node enters `Degraded` when any of:
- ≥ 1 device in `Failed` state (I-D2)
- Any device reports SMART wear > 80% (SSD) or > 50 bad sectors (HDD)
  (below the auto-evacuation thresholds of I-D3 but worth flagging)
- Sustained error rate > 0.1% on any device over 5-minute window
- Node self-reports clock quality `Unsync` (I-T6)

A `Degraded` node clears to `Active` automatically when all
degradation conditions resolve — no admin confirmation required.
`Degraded` is an observation of device/health conditions, not an
operator decision; when conditions clear (e.g., failed disk swapped
via `AddDevice`, SMART warning resolved, error rate drops), the
corresponding `DegradationReason` is removed, and when the list
empties the node returns to `Active` and resumes accepting new shard
assignments.

Degradation does not trigger automatic drain. The operator decides
whether to drain based on degradation severity. A future ADR may
add auto-drain policies (e.g., "drain after 24h degraded").

#### Failed detection and recovery

A node enters `Failed` when no heartbeat has been received for the
`node_failure_timeout` (default 30s, configurable). This is detected
by the control plane's node health monitor.

On failure:
- Raft election handles leader failover for affected shards (~300ms)
- The node's shards continue with remaining voters (RF-1 temporarily)
- No automatic voter replacement — the node may recover

If the node recovers (heartbeat resumes):
- Returns to `Active` (or `Degraded` if pre-failure conditions persist)
- Raft log catch-up from leader (snapshot if too far behind)

If the operator decides the node is permanently lost:
- `DrainNode(X)` transitions `Failed → Draining`
- Voter replacement proceeds as normal (the failed node's voter slots
  are replaced on surviving nodes)

**Evicted is terminal.** Re-adding a node requires a fresh node
identity (new `NodeId`). This prevents stale state from a previously
evicted node from contaminating the cluster.

**The groups with fixed voters (amendment, 2027-01-02).** The control plane and the
audit log have every node that the cluster began with as a voter. No node is left
that could take an evicted one's place, so their membership shrinks: once the
evicted node has not answered for 15 seconds, the group's leader removes it
(`crates/kiseki-raft/src/tend.rs`). Until then it keeps its vote, as it hands over
its last audit records in its last seconds and only a voter may; one that is started
again and again keeps it for a minute. An evicted
node that was cut off when it lost its vote becomes a learner when it answers
again, so that it learns of its eviction and ends; it gets no vote. That needs its
address, so it stays in `KISEKI_RAFT_PEERS` until it has ended.

A group shrinks only by a majority of the voters that it has. So a drained node is
evicted only when the voters that answer are a majority without it, and no node that
was evicted before has its seat still. Until then the drain waits, and the leader
of the control plane says so in its log.

### 2. Node state storage

Node state is stored in the control plane's Raft group alongside the
namespace shard map (ADR-033). Data model:

```
NodeRecord {
    node_id: NodeId,
    addr: String,
    state: NodeState,         // Active | Degraded | Failed | Draining | Evicted
    degradation_reasons: Vec<DegradationReason>,  // empty when Active
    drain_progress: Option<DrainProgress>,
    last_heartbeat: HLC,
    joined_at: HLC,
    state_changed_at: HLC,
}

DegradationReason {
    kind: DegradationKind,    // DeviceFailed | SmartWarning | HighErrorRate | ClockUnsync
    device_id: Option<DeviceId>,
    detail: String,
    detected_at: HLC,
}

DrainProgress {
    total_shards: u32,
    completed_shards: u32,
    in_flight_shards: Vec<ShardId>,
    pending_shards: Vec<ShardId>,
}
```

### 3. Drain protocol

#### Pre-check (I-N4)

Before accepting `DrainNode(target)`:

1. For every shard where `target` holds a voter slot, compute the
   voter set after removal: `remaining_voters = voters - {target}`
2. For each shard, check whether a replacement voter can be placed
   on a surviving node in `{Active, Degraded}` state that is not
   already in the voter set (Degraded nodes are eligible as drain
   replacement targets because they are still serving traffic —
   ADV-035-10)
3. If any shard cannot find a replacement host:
   reject with `DrainRefused: insufficient capacity to maintain RF=N`
4. Record the refusal in the cluster audit shard (I-N6)

**Why refuse rather than auto-add:** the operator is in the best
position to choose which replacement hardware to add. Auto-provisioning
would require infrastructure integration (cloud API, BMC, etc.) that
is out of scope.

#### Phase 1: Leadership transfer (I-N2)

For every shard where `target` is the leader:

1. Select a new leader per I-L12 (fewest leaders for namespace,
   tie-break on lowest NodeId, from the existing voter set)
2. Use openraft's `trigger_transfer_leader()` to transfer leadership
3. Wait for the new leader to confirm (election completes)
4. `target` is now a follower (or voter) for this shard, not leader

Leadership transfers are fast (single election round, ~300ms worst case)
and do not require data movement.

#### Phase 2: Voter replacement (I-N3, I-N5)

For every shard where `target` holds a voter slot:

```
1. Select replacement node:
   - Active node not already in the shard's voter/learner set
   - Per I-L12: fewest leaders for the namespace, tie-break NodeId
2. Add replacement as learner: AddLearner(replacement, addr)
3. Wait for learner to catch up to leader's committed index
   (snapshot transfer if far behind)
4. Promote learner to voter: PromoteVoter(replacement)
5. Remove target from voter set: RemoveVoter(target)
```

**Critical invariant:** at every intermediate step, the shard has
≥ RF voters. Step 4 (promote) runs before step 5 (remove), so the
voter count temporarily increases to RF+1 before dropping back to RF.

**Draining a Failed node (ADV-035-5)**: voter removal of a Failed
node proceeds via the Raft leader without the target's participation.
The leader commits the membership change; the removed node does not
need to acknowledge. If the removed node later recovers with stale
membership, it receives `AppendEntries` with a higher term that
includes its removal — it steps down and does not attempt to rejoin
the voter set. The `NodeRecord` in the control plane (state=Evicted)
is the authoritative source; stale Raft state on a recovered-then-
evicted node is harmless.

#### Concurrency control (I-SF4)

Voter replacements for different shards can run in parallel, bounded
by:

```
max_concurrent_migrations = max(1, active_node_count / 10)
```

This prevents Raft instability from too many simultaneous membership
changes. Remaining replacements are queued and processed in shard-ID
order.

#### Phase 3: Eviction

When all voter replacements complete (and leadership is transferred
for all affected shards):

1. Transition node state: `Draining → Evicted`
2. Record transition in cluster audit shard (I-N6)
3. Signal completion to the operator with a per-shard summary

### 4. Drain cancellation (I-N7)

**Architect validation of A-N7:** drain cancellation with no rollback
of completed voter replacements is confirmed as the correct behavior.

Rationale:
- Rolling back completed voter replacements requires removing the new
  voter and re-adding the old one. This is complex and risks a window
  where RF drops below 3.
- The completed replacements are valid placements — they just happen
  to not include the original node. The cluster operates correctly.
- If the operator wants the cancelling node to rejoin specific shards,
  they can use explicit voter management (future `AddVoterToShard` RPC).

On `CancelDrain(target)`:

1. Verify `target.state == Draining` (reject if Active or Evicted)
2. Abort in-flight voter replacements (learners being added for
   pending shards are removed)
3. Transition: `Draining → Active`
4. `target` resumes accepting new leader and voter assignments
5. Shards that completed voter replacement remain with their new
   placement — no rollback
6. Record cancellation in cluster audit shard

### 5. Audit events (I-N6)

| Event | Fields | Audit shard |
|-------|--------|-------------|
| `NodeDegraded` | node_id, reasons, timestamp | Cluster |
| `NodeDegradationCleared` | node_id, timestamp | Cluster |
| `NodeFailed` | node_id, last_heartbeat, timestamp | Cluster |
| `NodeRecovered` | node_id, downtime_duration, timestamp | Cluster |
| `NodeDrainRequested` | node_id, admin_id, from_state, timestamp | Cluster |
| `NodeDrainRefused` | node_id, admin_id, reason, timestamp | Cluster |
| `NodeDrainCancelled` | node_id, admin_id, reason, timestamp | Cluster |
| `NodeLeadershipTransferred` | node_id, shard_id, old_leader, new_leader, timestamp | Cluster |
| `NodeVoterReplaced` | node_id, shard_id, replacement_node, timestamp | Cluster |
| `NodeEvicted` | node_id, admin_id, timestamp, per_shard_summary | Cluster |

All events include the admin identity (from mTLS or IAM session) and
are independent of device state transitions (I-D2).

### 6. Failure handling (F-O4)

The drain orchestrator persists progress in `DrainProgress` (stored
in the control plane Raft group). On crash:

1. On restart, scan for nodes in `Draining` state
2. Load `DrainProgress` to determine which shards have completed,
   which are in-flight, and which are pending
3. Resume from the last known state:
   - In-flight: check if the learner was promoted; if not, restart
     from step 2 (add learner) for that shard
   - Pending: process normally
4. Report resumed drain progress to operator

Because voter replacement is always `add → catch-up → promote → remove`,
and each step is observable via the Raft membership state, the
orchestrator can safely determine where it left off.

### 7. Code changes required

| File | Current state | Required change |
|------|--------------|-----------------|
| `kiseki-control/src/` | No node lifecycle | Add `node.rs`: `NodeRecord`, `NodeState`, `DrainOrchestrator` |
| `kiseki-raft/src/membership.rs` | Primitives exist | No change — orchestration calls existing `validate_membership_change` |
| `kiseki-control/src/namespace.rs` | No node-aware placement | Placement must exclude Draining/Evicted nodes |
| `kiseki-audit/src/` | No drain events | Add drain event types |
| `kiseki-server/src/runtime.rs` | No drain endpoint | Add `DrainNode`, `CancelDrain` RPC handlers |

### 8. CLI interface

```
kiseki-admin node list                    # show all nodes with state
kiseki-admin node drain <node-id>         # initiate drain
kiseki-admin node drain-cancel <node-id>  # cancel in-progress drain
kiseki-admin node status <node-id>        # detailed drain progress
```

## Consequences

### Positive
- Safe, automated node retirement with RF preservation at all states
- Operator has cancellation lever (I-N7)
- Crash-safe: progress persisted in control plane Raft
- Concurrency bounded to prevent Raft instability
- Full audit trail for compliance

### Negative
- Drain requires at least one extra node in the cluster (cannot drain
  a 3-node cluster without adding a 4th first)
- Drain can be slow for nodes with many shards (bounded by migration
  concurrency cap)

### Neutral
- No change to Raft consensus protocol
- No change to data path
- Evicted state is terminal — consistent with "cattle not pets" for
  storage nodes

---

## Amendment (2026-12-13) — Observing learner catch-up, and what happens when it does not arrive

§78 makes `Draining → Evicted` *"Automatic: all voter replacements
complete"* and §115 specifies *"Raft log catch-up from leader (snapshot if
too far behind)"*. Neither says how a caller **observes** that catch-up,
nor what to do when it never completes. Two additions:

**1. `RaftMembershipAdapter` gains a catch-up query.** The trait
(`kiseki-common/src/raft_adapter.rs`) exposes `add_learner` /
`replace_voter` / `voter_ids` and has no way to observe progress — yet
`add_learner`'s own doc says *"so it can catch up before being
promoted"*. Add:

```rust
/// Replication progress for `node` on the current shard, as known to the
/// leader: (last_applied, leader_committed). Used to gate promotion.
fn replication_progress(&self, node: NodeId)
    -> MembershipFuture<'_, (u64, u64)>;
```

The data already exists: openraft tracks `committed`
(`kiseki-raft/src/log_store.rs:122` `save_committed`) and exposes
per-node replication progress via `metrics()`. It goes on the adapter
rather than a second trait, so the drain orchestrator keeps a
one-trait dependency surface.

**2. A catch-up timeout aborts the drain; it does not promote.** The
replacement voter is promoted only while
`can_promote_caught_up_learner(applied, committed)` holds. On a bounded
timeout, **abort** — proceeding would re-introduce exactly the
under-replication risk the gate exists to prevent, and an operator
override would make the gate advisory.

*Origin: ADR-053 was deleted as a restatement of §§164-188 — its own
Context line declared it an implementation of this ADR's §3 — but these
two points were genuinely absent here. See
`specs/escalations/2026-12-13-adr-frugality-review.md`. Implementation
remains Phase 20d.*

## Amendment (2026-12-25) — A draining node does not lead the control plane

*Architect default.* `I-N2` speaks of the shards that a node leads. The same holds for the control plane: a draining node that leads it stops
leading it, in favour of the voter that stays, answers, and has most of its log (`drain_driver.rs::control_heir`).

**Why.** The control-plane leader looks in its own replica of a shard for how that shard's split went (ADR-033 §3a). A drained node has left
the shards, so it would never see the end of a split. The upper half of the shard would then take no writes until the drain is over.

**Limits.** If no voter that stays answers, the node keeps leading it. The new leader starts the drain's time limit again, as after any
change of leader.

**The voter is told since 2026-12-29.** Before, our transport dropped the message (`tcp_transport.rs`, `transfer_leader`), for the control plane and for the shards
alike. The others elected a leader when the old one fell silent, about 5 s later by the configured timeouts, and whoever stood first
won, also another draining node. Now the voter that is named stands at once, and the others vote for it. One that may not
stand (it does not vote, or its membership does not name the disk that it has) does not, and then it goes as before. So it does with a
node of an older version, which does not know the message.

**Which voter gets a shard** (Phase 1, step 1): `kiseki-server/src/leaders.rs`, through the verified `prefer_leader_candidate` and
`node_accepts_new_leadership`. Of the voters that do not drain, have answered the leader within 3 s and have all that the leader
has applied, the one that leads the fewest shards of the namespace as far as this node knows. Until 2026-12-29 it was the lowest id. One that is
behind would stand in vain, and nobody would take a write meanwhile; one that has just come back leads nothing, and would be asked first. If there
is none, the node goes on leading the shard. It asks again after 3 s, also when it has named one: two that are named one after the other would
stand against each other.

## Amendment (2026-12-28) — A dead node that another missing node holds up

A drain waits for ever if a shard has another voter that does not answer or may have lost writes
(ADR-047 R3-9). Two cluster admins can force the node out of such shards at the risk of losing
acknowledged writes; the design is ADR-047 R3-13. For the drain it means:
- While a request to force the node out is open or approved, the drain is not aborted at its bound.
- Cancelling the drain ends the request.
- A shard with an approved request tries that first. Whoever's
  removal failed last is tried last, so one stuck removal does not hold up the rest.

## Amendment (2026-12-29) — The concurrency cap, and a drain that goes on is not aborted

*Architect default.* §3's cap was not built: every shard leader changed its shard's voters as soon as a drain began. It is now
(`kiseki-server/src/drain_queue.rs`, through the verified `migration_within_concurrency_cap`).

**No coordinator.** Every node has every shard, as a voter or as a learner. So each leader sees which shards still have a draining voter and puts
them in the same order: those whose new voter is promoted already, then by shard id. The first `max(1, active_node_count / 10)` go. The nodes
that drain are not counted.

**What counts.** A shard has its turn from the promotion of the new voter until no draining node votes in it. A leader hands over at once (`I-N2`);
that changes no voter. Learners are added when a node joins and not for a drain, so there is nothing else to wait for.

**What does not wait.** A shard that lost a member's disk (`I-L2`) does not wait for its turn, neither to remove that member nor to promote one in its
place, and neither does the removal of a learner. A shard that two admins force a node out of
(ADR-047 R3-13) is not in the queue at all, because their word holds for an hour.

**A shard that stands still.** If the members of a shard that has its turn do not change for 60 s, it goes to the end. So one shard whose learners
do not catch up does not hold up the others.

**The bound of 2026-12-13 counts from the last progress.** With the cap, a drain of many shards takes longer than 30 minutes without
anything being wrong, and aborting it would only make the operator begin again. The time starts anew whenever fewer shards and chunks are left on
the node than ever before in this drain. What goes and comes back is no progress. While some shard cannot be read, nothing is counted and the time runs on. A drain
that is stuck is aborted as before. So is one in which more than 30 shards stand still one after the other, 60 s each: the node is `Active` again, which loses nothing.

**What the cap costs.** To drain a node that is dead is also the way to replace its voters. With the cap the shards at the end of the queue have two live
voters of three for longer than before, and a second node that dies then leaves them without a majority until it is back. If every
learner has caught up, a leader needs two ticks of the driver (1 s) for a shard, so the last of 200 shards has its turn after a little more than three minutes; each shard
that stands still adds one. We accept that, because `I-SF4` asks for the cap. *(Adversary, 2026-12-29.)*

**Limits.** The cap protects Raft from too many changes of membership; it is a policy, and no acknowledged write depends on it. A shard whose removal is stuck
is moved to the end with its fourth voter and no longer counted, so there can be several of those at a time. Each node judges by what it has
applied and by its own clock. After a restart, or when a shard is moved to the end, two nodes can disagree for up to a minute, and one shard more can
change.

## Amendment (2027-01-02): a node is added, and a seat moves

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 5 to 9 and 17 to 24 of `specs/implementation/phase-32-order.md`). Until then: no node can be added to a production cluster, `(new)` → `Active` above has no steps, a drain
finds its replacement in a learner that is there already, and what moved away from a node is not freed there.

The designs are `specs/implementation/phase-32-adding-a-node.md` and `specs/implementation/phase-32-three-nodes-per-shard.md`. Architect defaults, but for what is the owner's: nodes are added before the release.

**1. The list of nodes** (`I-N8`) is in the control plane's log: number, addresses, the fabric id and the disk that were seen, and whether the node is *joining* or `Active`. `KISEKI_RAFT_PEERS` is how a node finds
the cluster, and no longer says who is in it. Until the first node is added everything goes by the setting, as today. A number is used once, also that of a node whose join was cancelled.
*As built so far:* within a node there is one source (`ClusterNodes`, `crates/kiseki-common/src/cluster_nodes.rs`) that is asked each time who can have something and who may get something. It holds the setting of the
start, and only tests change it. Who leaves out an evicted node still asks the control plane for that.

**2. `(new)` → `Active`** is `kiseki-admin node add`, by a cluster admin, on record before and after, one node at a time:
- *Joining:* the node gets the control plane as a learner. Its ports for clients are closed. It gets no chunk and no seat, and a drain does not count it. Whoever needs the answer of every node asks it too.
- *`Active`* when `I-N10` is met. It does not have to vote for that. Then it serves clients, and gets new chunks, pieces of old ones and seats.
- *Refused* while another node joins or drains, in maintenance, with a used disk, number or address, while a node that answers is too old to know the command, and in a cluster of one node, whose log is not a Raft log.
  A member that is away does not stop it, and is named.
- `node add cancel` takes a joining node out again, in both groups of 3.

**3. Who votes in the control plane and the audit log** (`I-N9`). At most seven, and an odd number. All other nodes are learners of the control plane. A vote is given only if the voters that hold everything are a majority
with the new one **and without it**, so a new node that dies at once stops nothing. The vote of a node that leaves goes to a learner in one change, which needs a majority of the old and of the new voters.

**4. A drain opens the seat that it needs** (§3, phase 2; `I-L18`). Step 2 opens the shard on the chosen node, which no longer has it as a learner. The change is a command of the control plane with a number, so the next leader goes on with it, and the cap of
`I-SF4` is that of the cluster and no longer what each leader sees.

**5. The old replica is removed** (`I-N3`): when the change is committed and all members of now are complete. A mark that outlives a crash is written first; from then on the replica does not answer and is not opened. Then the log, the rows and the files go, then the
node says that nothing is left, and the mark goes last. Only then may the node become a member of that shard again.

**6. Room.** The movers of chunks and of seats fill the new node and then stop by themselves: of chunks about one in N+1 pieces, as placement would have it, and a seat from the fullest disk to the emptiest. The old piece of a chunk goes by `I-C10`.
**A retention hold does not keep these three** (owner, 2027-01-02): a surplus piece, the small objects of a replica that left, and that replica go once it is proven that the data is complete without them. Small objects that no row names any more are no copy too many: they wait for the hold.

**7. Eviction** asks the leader of every shard whether the node has a seat or a living piece there. A shard that does not answer counts as "not yet".

**Degraded nodes** (ADV-035-10) stay as they are: a node that is `Degraded` is no joining one, and counts for a drain as before.
