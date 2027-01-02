# A voter that lost its disk still votes

**Status** (2027-01-02): **closed.** Merged as #608; scenario "A node that lost its disk
is taken in again (I-L2)".

**Earlier status:** built 2026-12-26 on `fix/lost-disk-does-not-vote`; closed when that is merged. Raised 2026-12-24, adversary review of the control plane's
snapshot. **To:** architect, implementer.
**Severity:** high. An acknowledged write can be lost (I-L2, clause (D)) after
the loss of one disk, which is inside the failure model (F2).
**Found by:** reading Kiseki's and openraft's code (`0.10.0-alpha.21`).
**Reproduced** 2026-12-26 on three real Raft nodes: of the acknowledged writes 1 and 2, two nodes were left with 1 only, and
the Raft of the third, which had both, stopped on an assertion of openraft's.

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

Before this was built, a node with an empty disk must not start under its old
id. Now it can: see the design.

## Design (architect, 2026-12-26, revision 2, as built)

**The rule.** A node that lost the store of a group counts as a member that is gone for good. It takes no part in the
group (no vote, no log entry, no snapshot, no intent) until the others have taken it out by a committed membership
change. After that it is a new member under an old id: a learner first, a voter once it has caught up.

Refusing votes alone is not enough. A node that forgot a vote for term 9 would take entries from the leader of term 8,
and its acknowledgement would count towards a commit that the leader of term 9 undoes. A membership change that is
committed without the node has a quorum of members that forgot nothing, so Raft's own argument covers what comes after it.

**It does not cover what came before.** The node gets the log from its start, and on the way it has the memberships from
before its loss, in which it is a voter. A majority of such a one can lack an acknowledged write, if the members changed
after it: voters {1,2,3}, node 1 is cut off and drained, 4 takes its place, 3 loses its disk and is taken in again. While 3
has only the log up to the change, 1 and 3 are a majority of the voters that it knows. Its vote for itself is no request, so
nobody can refuse it, and 1 grants its own, because 3's log is longer. **So a member stands for election only once its
membership names the disk that it has.** Every such membership comes after the change that took the old member out. Found by
the second review; `kiseki-audit/tests/lost_disk.rs::a_member_stands_for_election_on_its_own_disk_only` showed it.

**How it is known.** Each data directory gets a random disk id, made once and synced before any group is opened. The
group's membership holds the disk id of each member, beside its address (`KisekiNode`). Every Raft request names the disk
id that the sender's membership has for the receiver, and a receiver with another disk refuses it. The requests about
intents name no disk: a receiver answers them only if its own shard membership names it with the disk it has.
- So a lost member is closed without having to know that it is one, and opens when the others have added it again under
  its new disk. Nobody has to tell it.
- A leader that still has the old membership names the old disk, and does not get its acknowledgement.

**How a group begins.** The member that begins it asks the others for their disk and whether they have the group, and
begins only if none has it. A saved vote without a log is no group: nothing was committed then.
- *The control plane's group, the audit group, the keyserver's two groups.* All others must have answered. So the first
  start of a cluster needs all its nodes, not a majority. Later starts do not.
- *A shard.* The control plane's own membership says which disk each node had at the position of its log where the shard was
  made. No new command is needed for that; the control plane's state keeps it, also in its snapshot. A shard can so be made
  while a node is away, as before. A silent member is named by the disk that the control plane had for it, so it is not
  taken for a lost one when it comes back. An answer counts only if it comes from the disk that is named.

**The way back.** The leader sees that a member refuses because of its disk. It removes the member, waits until a committed
membership does not name it at all (openraft keeps the old progress of a member that stays as a learner), adds it as a
learner with the new disk, and makes it a voter once it has caught up. All members that are left must have answered the
recovery round, as for a dead voter (ADR-047 R3-9). A node that does not answer is not added until it does, and holds up
no other. A change that was left half made (openraft makes it in two steps, and nobody does the second if the first one's
caller is gone) is finished first. The copies of the member count again once it has promised the settled floor; while a
member is fenced, the leader moves the floor also on a shard without writes, because only a new floor asks for a promise.

- *A shard:* the drain driver does it, one member at a time.
- *The fixed groups:* a task on each member does it. It takes back only members that this node has seen as voters (kept in
  `raft/<group>.voters`), so a node that was only added to the configuration does not become a voter of these groups.

**Defaults (the owner may reverse).**
- The floor of I-N3 is for a drain, which has a choice. A member whose disk is gone is no voter that could be kept,
  so taking it out is no drain, and a 3-node cluster may go to two voters for as long as the repair takes.
- With 2 or 4 voters and half of them lost, nothing can be committed. The group stays closed, and nothing is lost by
  itself. Only an operator can give up the lost ones; that is the question about removal with loss that the owner has.
- Two members of one shard that are lost at the same time wait for the operator too.
- One group's directory that is gone from a disk that is still there: the node refuses to start and says which. It keeps
  a note of each group it has opened. The operator then empties the whole data directory.
- While the audit group is short of a voter, another node can restart in production: the check of its membership at the
  start counts the members that are on their way back.
- With five voters, a leader that was itself taken in again may not know of the seat of another member that is missing at
  that moment. A later leader that has seen it takes it back. In the same case a member of the audit group that was taken in
  again can refuse to restart in production until the missing one is back.

**Revision 1** told "new" from "lost" by notes that the other members keep, and by the order of commands in the control
plane's log. The adversary review of 2026-12-26 broke both: notes are lost with the disks of those who keep them, one
after the other; a node that replays the control plane's log sees its old disk where it should see the new one; a
message "you may take part" can come late, after a second loss; and a leader with the old membership still counted the node.
Its proposal is this revision.

**Review of the build** (adversary, 2026-12-26, by reading). No execution was found in which one lost disk loses an
acknowledged write. Four high findings, all about the way back: the check at the start of the audit group, a change left half
made, a silent member taken for a lost one, and answers of an earlier round that still counted. Four medium and three low.
All are fixed but the last default above. A test that was repeated found one more, which the review had not: on a shard
without writes the fence on the returned member was never lifted.

**Second review,** of those fixes (adversary, 2026-12-26, by reading): 1 high, 1 medium, 2 low. The high one is in the
design and not in the fixes: the election above. It is reproduced and fixed. Fixed too: a group that never began because a
member had voted, and a fence that stayed on a slow voter. The medium one is the audit group's restart above, with five
members and two of them lost: accepted.

Not looked at: S3, NFS and FUSE reads on a lost node beyond the barrier; merges that wait for a voter while it is lost.
