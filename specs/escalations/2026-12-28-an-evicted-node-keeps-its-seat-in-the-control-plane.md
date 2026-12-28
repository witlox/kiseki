# An evicted node keeps its seat in the control plane

**Status:** open; default below. Raised 2026-12-28, Gate 1 of ADR-047 R3-13. **To:** architect, implementer. **Severity:** medium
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
