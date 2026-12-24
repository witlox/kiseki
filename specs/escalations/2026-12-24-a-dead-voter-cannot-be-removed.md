# A dead voter cannot be removed

**Status:** open. Raised 2026-12-24, adversary gate 2 of `I-L16` slice A. **To:** owner (what a forced removal may
lose), architect, implementer. **Severity:** high for availability; nothing acknowledged is lost.
**Found by:** reading. Not reproduced.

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

## Default (architect, not built)
An operator declares a node dead: it is switched off and will not return under its id. Then:
- **From the declaration on** no ingress node counts the node, and no node accepts its messages. "It will not return" is
  enforced, not only declared: it is removed unsealed, and an ingress node with an old membership could count its copy.
- **Without loss, and without asking further:** once the settled floor has passed everything that the dead node can have
  acknowledged, all of it is in the log, and the node can be removed. The bound is the highest max(wall clock,
  `settled_ms`) of the *other* voters, read at least one put timeout (3 s) after the declaration, plus 20 s
  (`MAX_AHEAD_MS`): each acknowledgement also needed one of them. If one of them does not answer, wait. The floor gets
  there if enough other voters are complete, which is the normal case. Used in step 1, this keeps step 2 from blocking
  the shard. (Gate 2: a floor at the declaration itself is not enough, a sequence may be 20 s ahead.)
- **If the floor does not move,** as in step 3, the removal can lose writes that were acknowledged only by the dead node
  and one that lost power. It then needs a second, explicit confirmation that names this, and an audit record.

The last point is the owner's: it lets an operator give up acknowledged writes. Until the owner has agreed, only the
part without loss is to be built.

**Until then:** bring the dead node back with its disk. If that is not possible, the shard stays in the state above.
