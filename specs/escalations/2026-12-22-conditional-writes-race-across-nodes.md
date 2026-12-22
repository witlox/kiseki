# Conditional writes on different nodes can both succeed

**Status** (2026-12-22): **open**. Found by source reading during the I-V1
adversary review; not reproduced on a cluster.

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

## Owed

The condition has to be judged where writes are ordered: carried in the
delta and decided when the shard applies it, with the outcome returned to
the client. That changes the delta format and the fast-ack path, because
a conditional write cannot be acknowledged before its outcome is known.
No lemma of the theorem covers conditional writes today, so the analyst
should say whether an invariant is missing.
