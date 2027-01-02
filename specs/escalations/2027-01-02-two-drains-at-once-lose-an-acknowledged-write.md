# Two drains at once can lose an acknowledged write

**Status**: open, 2027-01-02. Confirmed by reading the code; not reproduced by a run. The fix is decided (architect default, below) and not built.

**Date**: 2027-01-02
**From**: adversary (review of what Phase 32 step 1, part B, found in the code)
**To**: architect, implementer
**Severity**: High. A write that a client was told is stored can be gone, inside the failure model that the theorem allows (Ax-F F2, D2b). It is unlikely: it needs two drains that meet in one shard, a leader without a copy, and the loss of two nodes within about half a second. No release contains node drains, and there is no production cluster.

## What happens

A shard has the voters 1, 2 and 3; 4 and 5 are learners; 3 leads.

1. A write comes in at node 1. Nodes 1 and 2 store its intent. That is `min_acks` = 2 and a majority of three, so the client is told that it is stored (ADR-047). The leader, node 3, was not reached, and has no copy yet.
2. An admin drains nodes 1 and 2. The second drain is admitted, because three other nodes stay (`storage_admin/drains.rs`).
3. The drain's planner promotes a learner whenever fewer than three voters are not draining, however many voters there are (`drain_driver.rs` `plan`). So it promotes node 4, and one tick later node 5: **five voters**. A promotion asks nothing about intents; a removal does (it seals the voter and gathers its intents first).
4. The write is now on 2 of 5 voters. F2 lets a group of five lose the disks of two. If those are nodes 1 and 2, the write is on no disk.

- If the disks are gone for good, the shard stops and says so: every round needs four complete voters of five. Only a forced removal by two admins goes on, and it says that writes may be lost. That is a loud loss.
- If both nodes lose power while the intent is not yet flushed on either, they come back, all five answer, and the settled floor moves past the write without a word. That is a silent loss. It needs the flush of both nodes, every 100 ms, to have stalled.

What usually saves the write before that: the next tick of the drain seals node 1 and puts its intents into the log, or the leader's pull, every 5 s, or a read.

## Which layer is wrong

The code. `I-L18` (decided 2027-01-02) says of a shard's members: "While one is replaced there is at most one more." The planner makes two more. D2b and F2 stand.

The count of acknowledgements over both sets of voters while one change is under way, which is where the search began, loses nothing: the recovery asks so many voters that it meets a holder. The loss needs two promotions in a row.

## Decided (architect default; the owner may reverse it)

**A shard never has more than one voter above its replication factor.**

- A learner is promoted only while the shard has at most RF voters. The check is where every promotion passes (`RaftShardStore::promote_learner`), so that the mover of votes off slow disks (`by_itself/mover.rs`) is held to it too.
- With RF + 1 voters, the planner removes a draining voter before it promotes again: 3, 4, 3, 4, 3. The removal seals and gathers first, as today.
- So the floor of `I-N3` is counted over the voters that are left after the removal, draining or not: a voter that drains still votes and still holds everything. For one drain that is the same number as today. `voter_removal_keeps_floor` keeps its body; its input and its text change, and its bridge is checked against that.
- Not taken: amending D2b or F2 to allow the loss; refusing the second drain (an operator who empties a rack would have to wait for each node by hand).

## What is not shown

- That the limit is enough is not proven. A script over groups of two to six voters found no loss for a change of one voter and found the cases above for two. `DecoupledAckRaft` has one fixed set of replicas; a proof needs it to take a set that changes (Phase 32 step 7 brings `CompleteIsMeasured`).
- Nothing was run. The fix has to come with a test of two drains in one shard that fails first, a planted bug, and a scenario on real servers.
- Not read: more than two drains at once; a split or a merge begun while a change is under way; openraft beyond the lines named in `theorem.md` §8.
