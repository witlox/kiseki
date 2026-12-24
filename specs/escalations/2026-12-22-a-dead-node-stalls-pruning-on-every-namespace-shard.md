# A dead node stalls delta pruning on every namespace shard

**Status** (2026-12-24): **resolved** (#540). The owner chose a setting with
a sane default; it is built as `KISEKI_PRUNE_MEMBER_WAIT_S`. See "Decision"
and "Built" at the end.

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

## Built (2026-12-24)

`crates/kiseki-log/src/member_watch.rs`. What building it added to the
decision:

- **Unreachable** means that the member neither answered the round's question
  nor acknowledged Raft traffic. One that answers without a position holds
  the boundary, and so does one whose address the leader does not know.
- **No change of voters under way:** with a joint configuration it is not
  settled which majority counts, so nobody is left out.
- **A member the leader cannot reach may still reach the leader.** It could
  answer an object read on a confirmation of a few seconds ago while the
  boundary passes its view. While a member is left out, the boundary
  therefore also stays at or below the log's tip of 20 s ago, and a gateway
  uses one confirmation for at most 10 s (`READ_CONFIRMATION_MAX`), whatever
  staleness the namespace prefers. Nothing can set that preference today.
- **`I_V1` and `I_L4` did not change.** They speak of the views that serve
  reads (`derived`), and a member behind the boundary serves none. The
  bridges now take the bounds of each round instead of a fixed member list;
  `bridge_I_X3` speaks of the voters that bounded the last advance, and
  asks that they are a majority.

## Adversary review (2026-12-24)

Read-only review of the change. No path was found on which a member behind the
boundary answers with a client's old data at default settings. Fixed:

- **A majority held the base only at the moment of the advance.** A drain
  promoted a learner on its Raft index alone and removed voters without
  asking who holds the base, so it could end with one holder. It now asks
  before both steps (`drain_driver::plan_keeping_base`), and a learner can
  donate a base.
- **A base left the shard's namespaces out.** Without a control plane, a
  member that was away when a bucket was created would never have learned of
  it. The base carries the records now (transfer version 4).
- **A pull could stay with a donor that was away too.** It names the position
  it needs, and passes over a donor whose base ends before it.
- **The 10 s limit had a hole:** `KISEKI_GATEWAY_READ_RETRY_BUDGET_MS` was
  unbounded and extends how long an answer can take. It is capped at 5 s.
- **`bridge_I_X3` asked for enough voters, not for distinct ones** or that
  they are voters. It does now, and says which part the code answers for.
- **The scenario of `I-X3` could not fail any more.** Since a base install
  repairs a gap in seconds, a follower that pruning had passed looked fine at
  the end. It now asserts that no base was installed.

Not fixed here, older:

- Small objects are in no Raft snapshot:
  `2026-12-24-a-raft-snapshot-leaves-out-small-objects.md`.
- With a control plane, a namespace's policy changed after its creation is
  lost on a node at every restart, because boot restores the creation-time
  settings. An admin's next change through that node then reverts the first
  one for everybody. In the parity file's owed list.
- A gateway whose host was suspended judges a confirmation's age by a clock
  that stood still. Owed, with the same finding for the client.
- A voter that returns with old intents:
  `2026-12-22-late-and-stale-intents-vs-deletes-and-failed-writes.md`.

