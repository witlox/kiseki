# ADR-034: Shard Merge Mechanism

**Status**: Accepted
**Note (Phase 23e):** redb, named below as the metadata store, was removed by ADR-022 rev-7; every structured store is fjall. Read redb tables and `.redb` paths here as the rev-1 layout. The decision does not depend on the engine.
**Date**: 2026-04-25
**Deciders**: Architect + domain expert
**Adversarial review**: 2026-04-25 (10 findings across ADR-033/034/035: 3H 6M 1L, all resolved)
**Context**: ADR-033 (persistent namespace shard map), ADR-026 (Raft topology),
I-L13, I-L14, F-O6 (merge/split race)

## Problem

After splits (I-L6, I-L11) increase the shard count, sustained
under-utilization wastes Raft-group resources. Each shard consumes:
- One Raft group (3 voters × heartbeat + election overhead)
- Memory for the state machine and log buffer
- An entry in the namespace shard map

Without merge, shard count is monotonically increasing. A namespace
that had a traffic spike (triggering splits) and then returned to
baseline carries dead shards indefinitely.

## Decision

### 1. Merge eligibility (I-L13)

Two shards are merge-eligible when ALL of the following hold:

1. **Adjacent**: their `hashed_key` ranges are contiguous
   (`shard_a.range_end == shard_b.range_start`)
2. **Sustained underutilization**: combined utilization on every
   dimension (delta count, byte size, write throughput) has been below
   the merge threshold for the merge interval
3. **Ratio floor safe**: the post-merge shard count still satisfies
   I-L11 (`(shard_count - 1) / active_node_count >= ratio_floor`)
4. **No in-flight operations**: neither shard is currently Splitting
   or Merging (F-O6 ordering rule)

| Parameter | Default | Configurable by |
|-----------|---------|-----------------|
| `merge_threshold_pct` | 25% of split ceiling per dimension | Cluster admin (cluster-wide); tenant admin (per-namespace, within admin envelope) |
| `merge_interval` | 24 h | Cluster admin only |

### 2. Merge protocol: copy-then-cutover

**Decision**: copy-then-cutover (not leader-coordinated live cutover).

Rationale: copy-then-cutover is simpler and does not require
cross-shard coordination during the data path. The cost is temporary
doubled storage for the merged range during the copy phase, which is
acceptable because merge targets are by definition under-utilized
(combined < 25% of capacity).

#### Steps

```
Phase 1: Prepare
  1. Mark both input shards as state=Merging in the namespace shard map
     (atomic update through control plane Raft)
  2. Choose the merge target: the shard whose leader is on the
     least-loaded node (I-L12); if equal, lower ShardId wins
  3. Create a new shard "merged" with range [a.start, b.end)
     via control plane Raft, state=Merging

Phase 2: Copy
  4. Read all committed deltas from both input shards
  5. Write them to the merged shard in hashed_key order
     (interleave by hashed_key; within same hashed_key, preserve
     per-shard sequence order — this satisfies I-L14)
  6. Record a high-water-mark (HWM) HLC timestamp at copy start
  7. After initial copy, replay any deltas committed to input shards
     since HWM (tail-chase until gap < configurable threshold,
     default 100 deltas or 1 second)

Phase 3: Cutover
  8. Briefly pause writes to both input shards (< 50ms budget):
     - Set input shards to read-only via maintenance mode (I-O6)
     - Copy remaining deltas (the tail from step 7)
     - Update namespace shard map atomically:
       remove input entries, add merged entry with state=Healthy
     - Resume writes (now routed to merged shard)
  9. Emit ShardMerged event with input shard IDs, merged shard ID,
     merged range, and merge HLC timestamp
  10. Retire input shards (mark for Raft group teardown after a
      grace period — default 5 minutes — to drain in-flight reads)

Phase 4: Cleanup
  11. After grace period: tear down input Raft groups
  12. Delete input shard data from redb
```

#### 2a. How a merge keeps the state (I-L14; architect default, built 2026-12-25)

This replaces the steps above, "Write availability" and "Convergence timeout" below, §3, and the states of §5. ADR-033 §3a replaced copy-then-cutover for a split by a cut, for a reason that holds
here too: every node has the rows already. No delta is copied.

**Words.** `A` has `[a, m)` and `B` has `[m, e)`, by the map. **B takes A's part and stays; A leaves the map.** Not a new shard, as in step 3 above: that would leave three Raft groups where
two were, make both ranges wait, and need two logs to agree. And not A: a shard that gave a part away refuses that part for ever (ADR-033 §3a, "What a voter refuses"), and a merge often
undoes a split. A cut gives away the upper end, so all that B ever gave away lies at or above `e`, and never in `[a, m)`.

**The one deciding log is A's,** as in a split.

1. **Prepare** (control plane). `PrepareMerge` checks: one map, adjacent, neither reserved for a split or another merge, the floor of I-L11 kept (1.5 shards for each node that is not evicted, so three
   nodes keep five). It reserves A and B under one number. While they are reserved nothing may refuse the map change (ADR-033 §3a, step 1).
2. **Begin** (A's log): the whole range leaves. A's leader begins only when, as its node sees it, B is led, every voter of B has a replica of A, B has as many voters as an acknowledged write of A has
   copies, the logs of A and B have the ranges of the map, and nothing that either has begun or taken is without its End. If that takes more than 30 s, the merge is given up. A's voters note `barred` for every key, and A's leader gathers (ADR-033 §3a, step 3). Before the cut A's leader may abort,
   and does so after 2 s. A's members do not change from here to the end, and the drain leaves the voters of B alone while the merge is reserved.
3. **Cut** (A's log) at `P_A`. A's range is empty, and written as `[a, a)`. The child record names B, the part `[a, m)`, `P_A`, what is settled, `min_acks`, and the line of splits and joins that A comes from.
4. **Join** (B's log) at `Q`, by B's leader, from the child record in its own replica of A. B's range becomes `[a, e)`.
   - *Settled.* The entry is applied only if B's floor is at or above A's floor at the cut; B's leader runs a round first if it is not. Then the sets above the floors are united. With a lower floor
     B would take an intent again that A has. B's floor is not just raised: an acknowledged intent of its own can lie below.
   - `min_acks` becomes the larger one. Begin has checked that B has as many voters.
   - Maintenance does not refuse it, because the merge is decided. A second Join of the same number changes nothing.
   - Only a Join widens the range of a shard that has given a part away.
5. **Map** (control plane): `RecordMerge` makes B's entry `[a, e)` and moves A to the list of parents in one command. Only for the reserved merge, and a command that a node forwards only if the control-plane leader's own replica of B has the Join.
6. **End** (A's log), after the map change has been seen. A later split or merge of B waits for it. `AbandonMerge` ends the reservation of a merge that A's log has ruled out.

**What each node does at `Q`.** The hydrator of B stops at the Join until this node's A stands at `P_A`, and then takes all rows of A in the batch that sets B's position to `Q`. That batch also notes
durably that A's rows came. A node whose A is beyond `P_A` without that note has got a base of A without the rows; it pulls a base of B from beyond `Q`. The line of B names, for a join, both
positions: `P_A` in A and `Q` in B. In a split the two are the same.

*A node that was away* can start B from a base from beyond `Q`. The base brings all of A's rows with it, and replaces what this node had of A. If A itself came from a split of S, this node may still have
those rows as S's. So B takes no base until every shard in its line that was only split is at its cut here. Otherwise the base would skip those rows, and S would drop them later.

**A payload's key names its shard.** It is made of the row's key and the sequence. B's sequences can be below `P_A`, so B could otherwise overwrite or prune the payload of an entry of A.

**What is left of A.** It leaves the map and stays open, because its log holds the reference counts of the rows that it gave (`refs_in`), and it can be the namespace's own shard, which holds the entries about
it. It takes no key. The control plane keeps it in the list of parents, which is in the snapshot. A free id, the owner of a shard, the opening of shards at boot and after a snapshot, and the reclaim sweep
go by that list too; a split or merge that names a listed shard is refused. *So a merge does not save a Raft group yet.* That needs the counts and the namespace's entries to move, and then the closing of A: a step of its own.

**Pause (I-O1, A-O1).** B's range does not wait. A's waits from step 2 to step 5. If B loses its majority after the cut, A's range waits until B is back. The 50 ms above were for a copy that nobody
measured, and are not promised.

**Reads.** As ADR-033 §3a: a barrier that has waited for A asks whether it has children, and waits for B too. *An object read* is answered from a confirmation of a shard that is a few seconds old (ADR-040, I-CS2). A confirmation is about the range that the map gave the
shard when it was asked. When the map gives B more, B is asked again: else a node whose A is behind would answer for A's keys from what it knew of B before the join.

**The operator's merge** has to keep the floor of I-L11. The thresholds of I-L13 are for the scanner (§4), which is not built.

**Asking for one.** `MergeShards` takes the two ids in either order, and answers with the id of the upper shard. Any node can be asked. Without a control plane it is refused. `ListShards` goes on listing A,
with an empty range.

**A shard's log is told its range.** A namespace is made with several shards, and each log starts with the whole key space as its range. A Join needs the ranges to touch. So the leader of a shard writes the range
of the map into the log, once, before anything is begun. The log refuses it as soon as a split or a merge has made the range what it is.

`RetireShard` is gone, and with it `LogOps::merge_shards`, the copy phase and the events `ShardMerged` and `MergeAborted`: the audit log records the request and the outcome (I-A7). `RecordMerge` without the
reservation is refused.

#### Write availability during merge

- During Phase 2 (copy): writes continue to input shards normally
  (consistent with I-O1 / A-O1)
- During Phase 3 (cutover pause): writes are rejected with retriable
  error for < 50ms. This is the only unavailability window.
- After Phase 3: writes go to the merged shard

The cutover pause is bounded. If the tail-chase in step 7 keeps the
gap small (< 100 deltas), the pause in step 8 copies at most ~100
deltas, which at Raft consensus latency of ~250µs/delta takes ~25ms.

#### Convergence timeout and abort (ADV-034-2)

The tail-chase in step 7 has a convergence timeout (default 60
seconds). If the gap does not close below the threshold within the
timeout (e.g., because write rate exceeds copy rate), the merge is
aborted:

1. Tear down the in-progress merged shard
2. Mark input shards as state=Healthy (remove Merging flag)
3. Record `MergeAborted` event with reason `convergence_timeout`
4. The merge candidate scanner will re-evaluate eligibility on its
   next scan (5 minutes later); if write rate has subsided, the merge
   may be re-attempted

Similarly, the cutover pause in step 8 has a hard budget of 50ms.
If the remaining tail after entering read-only exceeds 200 deltas,
the cutover is aborted: read-write is restored on input shards, the
merged shard is torn down, and a `MergeAborted` event is recorded.
This prevents unbounded write unavailability.

### 3. Total order preservation (I-L14)

The merged shard's delta sequence is a consistent extension of both
inputs. This is achieved by:

1. Deltas are ordered by `hashed_key` in the merged shard
2. Within the same `hashed_key`, the original per-shard sequence
   order is preserved (deltas from shard A before deltas from shard B
   if A's sequence was committed first by HLC)
3. **HLC tie-break (ADV-034-6)**: if two deltas from different input
   shards have the same `hashed_key` AND the same HLC value (possible
   for truly concurrent writes across independent Raft groups), the
   delta from the lower `ShardId` is ordered first. This produces a
   deterministic total order that is arbitrary for concurrent writes
   but consistent and reproducible — which is all I-L14 requires.
4. The `ShardMerged` event records the merge HLC timestamp so
   consumers can distinguish pre-merge from post-merge sequences

Readers that were consuming from the input shards must switch to the
merged shard after the merge event. The stream processor detects
`ShardMerged` events via the control plane's event stream and
re-subscribes to the merged shard.

### 4. Candidate scanner

A periodic background task in `kiseki-control` (default every 5 minutes):

1. For each namespace, sort shards by range_start
2. For each pair of adjacent shards, check merge eligibility (§1)
3. If eligible, enqueue a merge operation
4. At most one merge per namespace at a time (serialized to avoid
   cascading merges)

*Order of building (architect default, 2026-12-31).* A merge saves no Raft group as long as the shard that gave its part stays open (§2a, "What is left of A"). Splits that begin by themselves
(ADR-033 §3b) and merges that do would then add one with every turn of the load. So first the closing of such a shard is built, then the scanner. The scanner will use what ADR-033 §3b
measures, its switch, its cap for the whole cluster and its rule for maintenance.

### 5. Merge/split race resolution (F-O6)

Shard state machine:

```
Healthy → Splitting (on split trigger)
Healthy → Merging   (on merge trigger)
Splitting → Healthy (on split complete)
Merging → Healthy   (on merge complete, for the merged shard)
Merging → Retiring  (on merge complete, for the input shards)
Retiring → removed  (after grace period)
```

A shard in `Splitting` or `Merging` rejects the other operation:
- Split request on a `Merging` shard → `ShardBusy: merge in progress`
- Merge request on a `Splitting` shard → `ShardBusy: split in progress`
- Merge request on a `Merging` shard → `ShardBusy: merge in progress`

The losing operation is re-evaluated after the winning operation
completes (the resulting topology may make it unnecessary).

### 6. Code changes required

| File | Current state | Required change |
|------|--------------|-----------------|
| `kiseki-log/src/auto_split.rs` | Split only; no merge | Add merge orchestrator (copy-then-cutover) |
| `kiseki-log/src/shard.rs` | `ShardState: Healthy, Splitting` | Add `Merging`, `Retiring` states |
| `kiseki-control/src/namespace.rs` | No merge path | Add merge candidate scanner, merge enqueue |
| `kiseki-gateway/src/mem_gateway.rs` | No shard map invalidation | Handle `ShardMerged` event, refresh routing cache |
| `kiseki-view/src/stream_processor.rs` | Subscribes to single shard | Handle `ShardMerged` event, re-subscribe to merged shard |
| `specs/architecture/api-contracts.md` | No merge operations | Add `MergeShard`, `ShardMerged` event |

## Consequences

### Positive
- Shard count is no longer monotonically increasing
- Reclaims Raft-group overhead from under-utilized shards
- Copy-then-cutover is simple: no cross-shard consensus needed
- Bounded write unavailability (< 50ms)

### Negative
- Temporary 2× storage during copy phase (acceptable: merged shards
  are by definition under-utilized)
- 50ms write pause during cutover (retriable errors)
- Adds `Merging`/`Retiring` states to shard lifecycle

### Neutral
- No change to the Raft consensus protocol
- No change to chunk storage or encryption
- Merge interval (24h) prevents thrash from transient dips (A-N6)
