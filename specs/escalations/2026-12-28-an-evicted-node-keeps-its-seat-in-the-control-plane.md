# An evicted node keeps its seat in the control plane

**Status:** built 2027-01-02, other than the default below (see "What was built"); the scenario "A node that was evicted no longer counts for the majority of the control plane" passed on real servers, four runs of four (2027-01-02). Raised 2026-12-28, Gate 1 of ADR-047 R3-13. **To:** architect, implementer. **Severity:** medium
for availability; nothing acknowledged is lost. **Found by:** reading.

## What happens
A drain takes a node out of every shard. The groups with fixed voters (the control plane, the audit log, the tenant keys) keep theirs:
`crates/kiseki-server/src/drain_driver.rs` says so for the control plane, and `crates/kiseki-raft/src/tend.rs` replaces a member only if it
lost its disk. A node that is gone for good and was evicted still counts as a voter there. With three seats the next failure
stops the group, and with the control plane every write (F-O8) and every drain.

Not checked: which nodes have the seats of the audit log and the tenant keys in a cluster that has grown.

## Default (architect)
Eviction hands the seat on: before a node counts as evicted, each group with fixed voters that has it adds a node that is not
draining and holds no seat, waits until that one has caught up, and removes the evicted one. The order is that of `I-N3`: first the new
voter, then the removal. If no such node exists, the eviction goes on and `kiseki-admin status` says that the group is one voter short.
These groups have no intents, so nothing of ADR-047 R3-9 or R3-13 is needed. It is an item of its own, after R3-13.

## What was built (2027-01-02)
The default asks for a node that holds no seat and could take it. There is none: every node that the cluster began with has a seat in the
control plane and in the audit log, and a node that was added later is refused under production (the audit group's members are fixed,
`audit_membership_verdict`). So the seat is given up, not handed on: 5 voters become 4, and 4 become 3. The leader of each group removes the
evicted node once it has not answered for 15 seconds. Not before: it hands over its last audit records in the ten seconds before it ends, and only a voter may (D32a).
The third group, the tenant keys, is not concerned: its members are the keyservers, which are no nodes of the cluster and are not drained.

The check at the start that compares the audit group's voters with `KISEKI_RAFT_PEERS` leaves evicted nodes out on both sides. Before, a node
under production refused to start with the evicted node taken out of the list; and with it left in, one whose disk was new would have, as it
never saw that voter (found by the review).

Also from the review: no node is evicted while one that was evicted before has its seat, or while the voters that answer are no majority without it.

Nothing says "one voter short", as the default wanted: the group is complete with the voters it has. How many nodes may fail is the cluster's size.
