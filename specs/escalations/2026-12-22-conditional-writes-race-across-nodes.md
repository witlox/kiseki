# Conditional writes on different nodes can both succeed

**Status**: **closed** (2026-12-26), GH #544. Found by source reading during the
I-V1 adversary review (2026-12-22). Reproduced on a 3-node cluster and fixed:
see "Decision" below and ADR-047 R3-12.

## What

`If-None-Match: *` promises that exactly one writer creates a name.
The condition is judged on the node that receives the request, inside
that node's composition store (`mem_gateway.rs` `write_impl`, then
`CompositionStore::create_with_name`). What leaves the node, a fanned-out
write intent on S3 and native object writes or a delta forwarded to the
shard leader otherwise, does not carry the condition. Two clients on two
nodes can therefore both find the name absent and both be told they
succeeded; the name goes to the write with the higher perspective
sequence. `If-Match`
has the same window, so an update can be lost.

On one node the check and the create share a lock, so writers there are
serialized.

## Fixed in the same change

A condition was also judged on a store arbitrarily far behind the log: a
node that had lost its store, or whose hydrator was halted, found no name
and replaced an existing object. A conditional write now meets the shard
leader's read barrier first, which narrows the window to writes that are
truly concurrent. Test:
`a_conditional_write_is_not_judged_on_a_store_behind_the_log`.

## Owed (done, 2026-12-26)

The condition has to be judged where writes are ordered: carried in the
delta and decided when the shard applies it, with the outcome returned to
the client. That changes the delta format and the fast-ack path, because
a conditional write cannot be acknowledged before its outcome is known.
No lemma of the theorem covers conditional writes today, so the analyst
should say whether an invariant is missing.

## Decision (architect default, 2026-12-26; built)

- A conditional write carries its condition in its Create, and the hydrator
  judges it in the log's order, as it does for MKDIR and rename (ADR-047,
  `NameCondition`). `If-None-Match: *` is `Absent`. `If-Match` is a new one:
  the name leads to that object.
- It is not acknowledged early. It meets the barrier of a synchronous named
  write, goes into the log itself, and is answered with its outcome: 412 if
  the log refused it, 503 if this node cannot tell what became of it.
- A name that is taken after the barrier is refused before anything is
  stored. Only writes that are truly concurrent reach the log and lose there.
- A `CompleteMultipartUpload` with a condition is refused (501) until it is
  judged the same way. It was ignored.
- **No new invariant.** The order of the log is clause (O) already, and what a
  condition means is a rule of the surface: ADR-014 says it.
