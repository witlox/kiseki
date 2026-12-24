# A dead voter cannot be removed

**Status:** the part without loss is built (ADR-047 R3-9, 2026-12-24); the part with possible loss waits for the owner. Raised 2026-12-24, adversary gate 2 of `I-L16` slice A. **To:** owner (what a forced removal may
lose), architect, implementer. **Severity:** high for availability; nothing acknowledged is lost.
**Found by:** reading.

## What happens
A voter is sealed and gathered before it is removed (I-V3, F2), so a drain of a node that never answers again waits for
ever. `enforcement-parity.md` has this as owed since 2026-12-22. Slice A makes it matter more (`N = 3`, `min_acks = 2`):
1. Node 1 dies for good and is drained. Learner 4 becomes a voter. Node 1 stays one: 4 voters.
2. Later node 3 loses power and comes back unsure of its last intents (ADR-047 R3-3).
3. A round needs 3 complete voters and has 2 and 4. Node 3 becomes complete only once *all* others have answered, and
   node 1 never will.
4. Reads that must see the latest write, and deletes, are refused for good. After a leader change nothing is
   incorporated. At 2,000,000 writes in that state the shard refuses more.

Before slice A the shard went on, at the risk of missing an acknowledged write.

## Default (architect)

**Without loss: ADR-047 R3-9.** If all other voters answer and none has lost anything, they fence the dead one: its
copies count for no acknowledgement any more. A recovery round after that finds everything that was ever acknowledged,
and the dead node is removed. No operator has to declare it dead. A drain in step 1 then completes, and step 2 no
longer blocks the shard. Test: `a_dead_voter_is_removed_and_its_writes_stay` in `crates/kiseki-log/tests/settled_floor.rs`.

**With possible loss: the owner's decision, not built.** If one of the others may have lost intents, or does not
answer, as in step 3, a removal can lose writes that were acknowledged only by the dead node and that one. It would need
a second, explicit confirmation by the operator that names this, and an audit record. The same holds for **two dead
voters of one shard**: each needs the other's answer. With 3 placed voters the shard has no quorum then anyway, but the
bootstrap shard has every node as a voter, so with 5 nodes a quorum is up and neither can be removed.

**Until the owner has decided,** in step 3 the dead node has to be brought back with its disk.
