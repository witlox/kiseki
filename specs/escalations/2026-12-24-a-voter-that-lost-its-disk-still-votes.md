# A voter that lost its disk still votes

**Status:** open. Raised 2026-12-24, adversary review of the control plane's
snapshot. **To:** architect, implementer.
**Severity:** high. An acknowledged write can be lost (I-L2, clause (D)) after
the loss of one disk, which is inside the failure model (F2).
**Found by:** reading Kiseki's and openraft's code (`0.10.0-alpha.21`). Not
reproduced yet.

## What happens

A shard has the voters 1, 2 and 3. A write is acknowledged with 1 and 3; 2 lags.

1. Node 1 loses its disk and starts again under its old id. It gets the shard's
   group from the control plane, with an empty log and no vote.
2. Node 3 is away for a moment, or slower. Node 2 asks for votes.
3. openraft's `handle_vote_req` compares the candidate's log with the voter's
   own. Node 1's is empty, so it grants the vote.
4. Node 2 leads with 1 and 2, without the write, and node 3's log is cut back to
   node 2's.

As the shard's recorded leader, node 1 also initialises the group again, and can
be elected itself if node 2's log is still empty.

Raft requires a voter to keep its log and its vote. The same holds for the
control plane's group, the audit group and the keyserver's (I-K21's test
restores a member that lost its disk, and lets it vote again).

**Since ADR-047 Rev-3 slice A** such a node also counts as complete for intents,
because its Raft log is as new as its intent store. A write that is acknowledged
with nodes 1 and 3 and not in the log yet, while node 1 is away and node 3 comes
back with an empty disk, is then passed by the settled floor, and dropped when
node 1 returns. Before, node 1 brought it back.

## Default (architect, the owner may reverse)

- A node that finds a group's store empty, and was not told that the group is
  new, does not vote in it and does not initialise it.
- It comes back as a learner: the leader takes it out of the voters, adds it as a
  learner, and makes it a voter again once it has caught up. The drain already
  moves voters that way.
- What tells "new" from "lost" has to be on the other members, not on the disk
  that is gone: the group's own membership log entry on a quorum.

Until this is built, a node with an empty disk must not start under its old id:
drain or evict the old id and add the node under a new one.
