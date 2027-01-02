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

**What is left of A.** (Since 2026-12-31 only until nobody needs its log any more: §2b.) It leaves the map and stays open, because its log holds the reference counts of the rows that it gave (`refs_in`), and it can be the namespace's own shard, which holds the entries about
it. It takes no key. The control plane keeps it in the list of parents, which is in the snapshot. A free id, the owner of a shard, the opening of shards at boot and after a snapshot, and the reclaim sweep
go by that list too; a split or merge that names a listed shard is refused. *So a merge does not save a Raft group yet.* That needs the counts and the namespace's entries to move, and then the closing of A: a step of its own.

**Pause (I-O1, A-O1).** B's range does not wait. A's waits from step 2 to step 5. If B loses its majority after the cut, A's range waits until B is back. The 50 ms above were for a copy that nobody
measured, and are not promised.

**Reads.** As ADR-033 §3a: a barrier that has waited for A asks whether it has children, and waits for B too. *An object read* is answered from a confirmation of a shard that is a few seconds old (ADR-040, I-CS2). A confirmation is about the range that the map gave the
shard when it was asked. When the map gives B more, B is asked again: else a node whose A is behind would answer for A's keys from what it knew of B before the join.

**The operator's merge** has to keep the floor of I-L11. The thresholds of I-L13 are for merges that begin by themselves (§4a).

**Asking for one.** `MergeShards` takes the two ids in either order, and answers with the id of the upper shard. Any node can be asked. Without a control plane it is refused. `ListShards` goes on listing A,
with an empty range.

**A shard's log is told its range.** A namespace is made with several shards, and each log starts with the whole key space as its range. A Join needs the ranges to touch. So the leader of a shard writes the range
of the map into the log, once, before anything is begun. The log refuses it as soon as a split or a merge has made the range what it is.

`RetireShard` is gone, and with it `LogOps::merge_shards`, the copy phase and the events `ShardMerged` and `MergeAborted`: the audit log records the request and the outcome (I-A7). `RecordMerge` without the
reservation is refused.

#### 2b. How the shard that gave its part is closed (architect default, 2026-12-31, rev 4)

`A` was merged into `B` (§2a). Two things follow, one after the other: the reference counts go to B as the last part of the merge, and later, when nobody uses A's log any more, its Raft group ends and its
files are deleted. What stays of A is a small record that does not change, and answers in A's place.

*Rev 1* moved the counts while the shard was being closed, and let its id vanish. The review found that every read of the namespace would then have failed for good if a living shard ever gave
something to A, that the sweeps would have stopped, that read pins could not be made or could lose bytes, and that the closing and an eviction could have waited for each other. *Rev 2* had the shape below; its review
found that the record must not stand where the open shards do, that pins from before the merge have to go on finding A's entry, and that B's log, not only its leader, has to refuse a merge meanwhile. *Rev 3* answered that; its review found that a node with a part of A could have lost rows of a shard that was split off from A, and that a dead A would have held B's members for good.

**The counts move inside the merge.** §2a's step 6, the End, has two steps before it. The merge is still in progress in A's log, so A's members stay as they are. The Join is a new kind of entry, which
says that a Take follows. Until the last part, B's *log* refuses to begin a split or a merge, as a leader whose replica of A lags could not tell, and it refuses the Join of a third shard. That one would then wait after its cut,
so its merge does not begin: whether B is taking is asked of the own replica of B, which has the Join if its range is that of the map. A Join of the old kind has no Take.

*B's members may change meanwhile*, as a dead node has to be replaced also if A has no majority. Only a node that is no member of A does not become a voter of B: if it came to lead, it would wait for A's rows for ever.

1. **Seal** (A's log), after the map change. From here on A refuses to give up or to add a reference, and to move a fragment; a drain passes it over. The refusal has its own answer, which only an applied entry gives. *It waits for read pins:* a pin keeps what is deleted only in the shard that counts the chunk, so A is not sealed while it has a pin from before its cut that B does not have. Such a pin is from before B was split from A, and ends within minutes (at most the longest time of a pin). One from after the cut is not waited for: B's entry decides what it sees, and there could always be a new one (review of the code, 2026-12-31, M1 and N3).
2. **Take** (B's log), by B's leader from its own replica of A, which is beyond the seal. An entry has at most 1,000 living rows of A, in the order of their keys, the key after which they begin, and whether
   they are the last ones. B applies it only if that is where it stands with A, so a second one changes nothing, also from a new leader.
   - B has no living row of the chunk: it takes A's as it is.
   - B has a dead row, also one that a read pin keeps: A's takes its place, and lives.
   - Both have one: the counts are added, and B's place stays. The bytes are there, because B's own row says so (I-L5).
   - Meanwhile both have rows. A chunk is needed if any shard says so (I-C2b), so nothing is freed too early.
3. **End** (A's log), once the replica of B on A's leader has the last part. A drops all its living rows and notes that B counts for it. Nothing of A keeps a chunk or a node any more, except for what a read
   pin keeps: that goes when the pin ends, in minutes.

How far the Take is belongs to B's state, the seal and the note to A's, and all three to the snapshots. The node's index of places follows both logs.

**Who counts for a row.** A row names the shard that counted for it when it was written. Everybody who asks for its count goes on from there by the note, as often as there is one: who gives up a reference,
and the repair of small objects. *Who gives up a reference* does so once. It asks B only if A *refused*, and only when this node's replica of A has the note, so that B has the row. Without an answer it does
not ask again: the reference stays counted and the chunk is never freed, as today. The client does not wait for it: the object is gone, and it is told so.
What waits is only in memory, for as long as the Take lasts, and there is a limit: beyond it, and if the node stops, the references stay counted. If B loses its majority meanwhile, everything waits until it has one again, as for B's part of the keys: there is no way back after the cut.

**Read pins.** The entries of a pin are made in the order of the keys, after those of the shards that have none. Two shards are asked at once only if they come from no common one. A row only ever goes to a shard
of higher keys, and so do counts, so who counts for a row gets its entry before who has it, also if a merge comes between (ADR-060 D1).
- A shard whose counts are elsewhere is left out when a pin is *made*. It refuses one after its End, with the answer that the shards have changed, and the pin is made again without it.
- Whoever *looks for* the entries of a pin, or *ends* one, still asks it while it is open. A pin from before the merge has an entry there, with a range.
- Whoever checks that a pin is whole does not miss it if this node knows that its counts are elsewhere: an entry with a range would be missed by the ranges.
- Rights can be judged by a position in it (ADR-059). For a pin without an entry there it counts as a shard that gave everything to B at the Join, and B's entry is asked.

**Closing.** Once a minute at most the leader of the control plane asks every node that is not evicted whether it `LetsGoOf` A. A node says yes if there

- the merge is in the map, and A's log is applied up to its End and has no read pin, nor one that ended a moment ago;
- it does not lack the bytes of small objects of A, which it could ask A's other members for;
- every shard that was merged into A has its End too: it could not see any more that A has its counts;
- the hydrator of B is beyond the Join and has A's rows, and has them all: nobody else reads A's log there, as the only other reader of one, a view, follows the bootstrap shard, which is never merged.

No answer is a no, and so is an answer from a node that does not know the question. Asked are the voters of the control plane, the nodes that the leader is configured with, and the members of A, except for those that are evicted, and the leader asks itself first. So this
waits for a node that is away, and costs a Raft group without rows. It begins nothing new, only clears what a merge left, so it does not depend on the switch of ADR-033 §3b (architect default, 2026-12-31). It is on record before it happens, as a split is. If all say yes, the command `CloseMerged` takes A off the list of merged shards and puts its record in a list of its own: what A
gave and to whom, from whom it came, its tenant, who counts for it. The list of merged shards goes on being that of shards which are open: the drain, the snapshot, the start of a node and `is_settled` take it so. An id in
the new list is not free. Each node then

1. stops the hydrator of A and waits until its last look is over: what it still stored would else come after another hydrator has dropped what is left of A. While a node starts, this waits until the hydrators are there;
2. gives the shard logs the record;
3. ends the Raft group, waits until it has ended, and deletes the files. A snapshot that the group was writing just then can appear afterwards: it goes at the next start, or when a system key is retired.

What cannot be done yet, a file that cannot be deleted included, is tried again each second, and all of it at each start: the control plane's log or snapshot names the record again. A shard that was split from A and is opened only now gets its tenant from the record. What counts the files of unknown shards for the retirement of a key knows the list.

What A counted as dead and no sweep had freed yet goes with A (accepted, 2026-12-31): the search for orphans frees those chunks, a day later. For as long a system key that they are sealed under cannot be retired, and an unreadable piece of one on a device that is being emptied can be reported as lost although nobody needs it.

The namespace's own shard is not closed, as it holds the entries about the namespace. So a namespace keeps one emptied shard at most.

**What the record answers.** Whoever goes through the shards comes to A by what others gave it, and has to go on from it. So the record is asked by a question of its own, `closed(A)`, before A is given up. To every
other question the log says that the shard is not here, as for one that never was: a hydrator that waits for A's rows takes any other answer for A being there.

| Question | Answer |
|---|---|
| A read, a delete or a sweep that goes through the shards | it does not wait for A and does not look at A's rows, and goes on to those that A gave to |
| Who counts for A | B |
| Whether A was born and is in the map, for the split that made it | yes |
| Whose A was, for a shard that A was split into | its tenant |
| A right that was judged by a position in A | that A gave everything to B at the Join |

A node that has not heard of the closing asks for A's leader in vain, and the read waits until it has.

**A node that comes later** gets the record with the control plane's snapshot and never opens A. It gets A's rows with a base of B: a hydrator that comes to the Join without them asks for one after a wait (ADR-040), and so
does that of a shard which was split off from A, however far this node had come in A. Before either takes one, *the node drops every row that it still has as A's own*. It can have a part of A, if it lost its disk after it was asked: a base passes
over rows that are another shard's, and the base of B would then take them away with A's.

What the composition store knows of what A gave, and at which entry of B, stays when A's files are deleted: a pin is read by it.

**Versions.** The seal and the take are new entries, and an older node stops at one. They follow a merge, which today only an admin asks for: *all nodes are upgraded before the next merge.* `CloseMerged` begins by itself,
but only after every node has answered a question that an older one does not know. A shard that was merged before that keeps its counts and stays open.

**What it costs meanwhile.** A drain waits for A's members until the End, as in every merge, and sees A's living rows on both sides until the End. A node whose replica of B is behind that of A sees them on neither side: it knows by A's record that they are on their way, and takes them for unknown, so that it evicts nobody (review of the code, 2026-12-31). B's snapshot grows by A's living rows. An automatic split of B is not reserved
before the last part (built after the review of §4a found that nothing saw to it).

**What is not done.** The list of records is never shortened. A record has some 200 bytes, and more if the shard was split often.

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

#### 4a. When a merge begins by itself (I-L13, I-O6; owner and architect, 2026-12-31, rev 5)

This replaces the scanner above. The owner's decisions (2026-12-30): merges begin by themselves, on by default, with a switch for the whole cluster; in maintenance nothing begins by itself; how
busy a shard is, is an average over a window. The rest are architect defaults. How a merge is made does not change (§2a, §2b).

*Nothing about a merge is urgent.* It saves the cost of an open shard, and while it runs it stops writes to A's keys, rewrites A's rows on every node, and ties the readers of B's keys to A's hydrator. So where a split goes ahead with a doubt, a merge waits.
(Rev 1 took over the rules of splits. Its review found that several of them point the wrong way for a merge: a full disk, a stopped cluster and a node that is cut off all make a shard look quiet.)

**Who decides.** The one that decides about splits (ADR-033 §3b), in the same round, and only in a round in which there is no split that could be asked for now (one that something holds back does not count): the node that leads the control plane, once a minute, and never in its first 10
minutes as leader. It proposes the same `PrepareMerge` as an admin's `MergeShards`, so every check of that holds.

**What is asked of a pair.** Two shards that are next to each other in the map, `A` below `B`. All of it goes through the verified `can_merge_adjacent_shards`:

| | |
|---|---|
| adjacent | A's range ends where B's begins |
| neither is busy | no split or merge of either is reserved, neither is in maintenance, and neither takes the counts of another (§2b) |
| rows, bytes, writes | what the two have together is below the merge threshold of the split ceiling, each by the verified `combined_under_quarter_ceiling`. They are measured as for a split. A log that was not looked at for 10 minutes yet is not known to be quiet. While small objects of some size are kept out of a log (its threshold is below the highest, `I-SF1`, `I-SF2`, `I-SF7`), its bytes say little: then 64 KiB, the highest size, are added for each delta that it took (not for each Raft entry, which can carry many). A delta has one small object at most, so that is never less than what would come in. With a threshold of 25 per cent it means fewer than 32 deltas a second for both shards together. The gauge has a reason of its own for it. The rate that splits go by does not change |
| enough shards are left | what `PrepareMerge` will ask (I-L11, the verified `can_merge_post_ratio_milli`): 1.5 for each node that is not evicted. Also in a namespace with fewer than 100,000 rows, for which no split is made for the nodes: a bucket that an admin made with nine shards on three nodes keeps five |

Besides, *A has at most 100,000 rows and at most 100,000 living rows of chunks* (dead ones do not go over; they are counted where they are, and only for a pair that is due). A's rows change hands in one batch on each node, and reads of them wait for it: 0.39 s for 100,000 (ADR-033 §3b, measured). A's counts go over in entries of 1,000, and from the first to
the last no reference that A counted can be given up; whoever deletes meanwhile keeps that in memory (§2b). A larger A is an admin's to merge.

**For how long.** All that must have been so for the merge interval, 24 hours, without a gap. Every node looks at every pair each minute and remembers since when it is so. The memory is of the pair and of the ranges that both have, and it begins anew
- when either range has changed, by a merge or a split;
- when a split or merge of either was reserved, or either was in maintenance, or the cluster was (ADR-025, W3), or this node took no writes because it had not heard of the control plane for a minute. *Without a control plane nobody can write, and every shard looks quiet (review of the code, 2026-12-31, M2);*
- when this node has asked for a merge of the pair, unless the control plane refused it or was not reached; also if what became of it is not known. *A merge that is given up can begin and end between two looks. The pair would be due still, and first, and be tried every minute;*
- when more than three minutes went by between two looks, or the node has started;
- when a shard of the namespace was split less than seven intervals ago, and at least three days, as far as the node has seen. The wait of a split goes up to 24 hours, so an interval of an hour is no measure for it. *Otherwise one name that is written all the time would keep the cluster busy for ever:* its shard is split because of the writes, the half without the name is quiet, is merged with its other neighbour after a
  day, and the next split comes when the wait of the last is over.

**Every node is asked, and one that does not agree is enough.** The question is `RoomForAShard`, as for a split, with the pair in a new field. It goes to all that the closing asks (§2b): the voters of the control plane, the nodes that this one is
configured with and the members of A and B, without those that are evicted. Each must say
- that it knows what a merge writes. An older node leaves the field out;
- that it has room (`I-SF2`). A's rows are rewritten before its files go;
- that its own hydrators of A and of B follow their logs. The question carries how far the leaders of A and B have come. The node waits up to two seconds until its hydrators have applied as much, and says no if one has not, is halted, still needs a base, or has an entry that it tries again. *An entry
  at the end of a quiet log would hardly be noticed by its distance from the end: a quiet log has no more.* *B's hydrator stops at the Join until A's is through.* On a node on which A's hydrator is stuck, the
  readers of a healthy B would be stuck with it;
- that it does not know the namespace as one that is used as a file system (`I-L8`). *Such a namespace is not merged by itself*, as it is not split by itself: only an admin could give back a shard that the cluster took, and by then programs rely on renames that worked for a while.

The nodes that lead A and B must also say that the pair has been quiet for the interval in their eyes. A replica that was cut off for a day has seen a quiet day.
A node that does not answer holds the merge back, for as long as it is away: the emptied shard could not be closed without it either.

**One at a time.** In the whole cluster no merge begins by itself while a split or merge is reserved, a shard still takes counts, or an emptied shard is still open. So the cost of merges is that of one, and shards that were emptied do not pile up while a node is away.
*Limit:* a shard that was merged before §2b was built is never closed, and stops the merges of its cluster. A metric counts it, and a warning names it once a day, with what keeps it open.

**What else holds it back.** The switch for splits by themselves, for the whole cluster, and `KISEKI_SHARDS_BY_ITSELF=off` on the leader: off is off for both. A voter of A or B that drains, or A or B without a leader. Maintenance of the cluster. The day goes on being over, except in maintenance, and while this node has not heard of the control plane.

**Which first.** The pair that has been quiet for longest, then the lowest keys. The nodes are asked about 16 pairs in one question, and the first that every node agrees to is merged. So one pair that a node refuses does not keep the others waiting. Those that something was against go behind all others, so that each has its turn.
*(How far a shard has come costs its leader a round of its own, and pairs can be due for ever. Rev 4 asked about all of them each minute; review of the code, M1.)* What the deciding node can tell by itself it does not ask: above all, that it knows the namespace as a file system. A node waits two seconds for all pairs together and answers for each. It has ten seconds to answer, and if it is late, that is not held against it when a split is asked about. A pair whose leaders do not say how far they
have come is left out. If the control plane refuses a pair, it is left alone for an hour.

**It is looked at again**, as for a split, when the answers are there and when the request is on record: the switch, the settings, what is reserved, whether an emptied shard is open, and that the pair is still quiet.

**It is seen when nothing comes of it.** A gauge has the number of pairs that are due, by what holds them back, as for splits (`kiseki_shards_not_split`). A pair that has been due for seven intervals, and three days, is named in a warning with the reason, once a day.

**Never by itself.** The bootstrap shard, which is in no map, and the namespace of the audit log's segments. Nor is a shard that a namespace names as its own ever A: it could not be closed (§2b). In a server's control plane every namespace names the bootstrap shard, and the check does not rely on it.

**What a split sees of it.** The decider counts a shard whose split is reserved twice, because the new one is not in the map yet. One that is being merged, or takes counts, brings none, and is counted once.

**It does not undo a split, nor a split it.** After a merge B is below the threshold, which is at most half of each ceiling, and has enough neighbours for the nodes. A split because of rows or bytes has halves that together are at the ceiling. One because of writes is covered by the seven intervals.

**On record** (`I-A7`): the request before `PrepareMerge`, as for a split; the outcome by the driver, as for an admin's, or by the decider if the control plane refuses it. Without the first record nothing begins.

**Settings.**
- A cluster admin: `kiseki-admin shards merges below=PCT after=HOURS`. The threshold is 25 per cent of each split ceiling, at most 50, and 0 means that nothing is merged by itself; the interval is 24 hours, at least 1 and at most 720. The kernel compares with a quarter, so it is given the ceiling times PCT / 25, rounded down.
- The *tenant's admin*, for a namespace of its own: `kiseki-admin shards keep <bucket> on|PCT|off`. `on` means that its shards are never merged by themselves, `PCT` that they are below that threshold, `off` that the cluster's holds. That is the envelope of I-L13: at each look the lower of the two counts, and what is stored stays as
  it was set. So who made a bucket with many shards for a load that is still to come can keep them.

One new command of the control plane for each; all nodes are upgraded before their first use, as for those of ADR-033 §3b.

**What is not done.** Only pairs are looked at, not three shards at once. Two nodes that both slept through a busy day, one of which decides while the other leads A or B, can take a pair for quiet that is not. The merge loses nothing (I-L14); B can be split again.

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

*As built (2027-01-02): this is the list of 2026. Nothing sends the event
`ShardMerged`: whoever holds an old map is refused by the shard and reads the map again. Where it is today:
`specs/architecture/enforcement-map.md`, I-L13 and I-L14.*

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

## Amendment (2027-01-02): merges of shards with the same members

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 16 and 18 of `specs/implementation/phase-32-order.md`). Until then: every node has both shards, and every node that is not evicted has to agree and to let go.

- **§2.** A merge needs both shards on the same nodes, because no row is copied. An admin who asks for another one is told which shard to move first. By themselves only
  shards with the same members are merged (`I-L13`).
- **§2b, §4a.** The members of the two shards are asked, and nobody else. So a node that is away and has neither of them holds up no merge.
- **References that are not given up yet** keep a merged shard open: it is closed when it has none left to give up (ADR-047, amendment of the same day).
