# A dead node stalls delta pruning on every namespace shard

**Status** (2026-12-24): **decided, not built** (#540). The owner chose a
setting with a sane default; see "Decision" at the end. Until it is built,
pruning waits. This is a progress and operations concern, not a safety
defect.

## What

I-L4 (2026-12-22, `round_members`) made the leader's watermark round
gather learners as well as voters. Under ADR-026 every node outside a
namespace shard's 3 voters is a permanent learner of that shard, kept by
`ensure_learners` (`raft_shard_store.rs`, D28g stage 1). So one
unreachable node now holds the delta GC boundary of **every** namespace
shard. Before the change it held only the shards it voted on, about 3/N
of them.

Nothing removes a dead node from membership. The only exit is the drain
(I-N3), so delta logs grow without bound until an operator drains or
replaces the node.

## Why it is not simply reverted

`I_L4`'s first conjunct requires the boundary to stay at or below every
derived view's watermark. Under D27a = (a), each replica's hydrator is a
derived view. The invariant's own text says "a stalled consumer blocks
GC for that shard", and that for view consumers it is unqualified. With
the voter-only gather, pruning passed a lagging learner, and the learner
then had to install a shard base. The new `@lemma:I-L4` scenario shows
it.

## Mitigated

The round now runs as its own task (`spawn_watermark_round`), so the
gather timeout on an unreachable member no longer holds up the
committer drain or the POSIX read barrier. Before this, the wait cost
one gather timeout (3 s) per round on every shard. The unit test
`a_round_waiting_on_an_unreachable_member_does_not_block_its_caller`
covers it.

## Architect default

Keep the safety rule. The skipped-round WARN names the missing members,
and `kiseki_log_watermark_round_skipped_total` counts per shard, so the
stall is visible. The remedy is the drain.

## Owed: a decision

The owner should decide whether a learner unreachable for longer than
some bound may be excluded from the round. It would then rejoin by
installing a transferable base (ADR-040 §D6.2). That is a change to what
counts as a derived view (the analyst's call), and it would trade a base
transfer on return for bounded log growth.

## Decision (owner, 2026-12-24)

"A setting with a sane default." The rest is the architect's reading of it,
which the owner may reverse:

- **Setting:** `KISEKI_PRUNE_MEMBER_WAIT_S`, how long a shard's pruning
  waits for a member that cannot be reached. **Default 86400 (24 h)**, the
  same bound I-A5 gives a stalled audit export. `0` means wait for ever,
  which is today's behaviour.
- **Only an unreachable member is left out.** One that answers but lags, or
  whose hydrator is halted, still holds the boundary, whatever its age.
- **Voters and learners alike**, but a round advances only when a majority
  of the shard's voters answered. The base below the new boundary is then
  still held by a quorum (I-L4's shard-base precondition).
- **The clock is the leader's own**, from the last answer it had. A new
  leader starts it again, so a change of leader can only lengthen the wait.
- **Coming back:** the member finds the log pruned past its position and
  pulls a base from a peer (ADR-040 §D6.2, built). It serves no read from
  its old position in the meantime; that has to be tested, not assumed.
- **Visible:** a WARN and a counter name each member left out.

Building it amends I-L4 and I-V1 (the boundary stays below every view
*except* that of a member left out), and with them the round's kernel,
`bridge_I_L4_members` and `bridge_I_V1_members`. Both rows are ENFORCED
today; the change lands with its proofs or not at all.
