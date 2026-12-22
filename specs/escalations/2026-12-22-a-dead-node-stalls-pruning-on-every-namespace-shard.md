# A dead node stalls delta pruning on every namespace shard

**Status** (2026-12-22): **open**. This is a progress and operations
concern, not a safety defect. The architect default is recorded below,
and the owner may reverse it.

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
