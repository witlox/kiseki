# A chunk write that is tried again after it lost its quorum is acknowledged without one

**Status:** OPEN. Next item after the NFS write buffers.
**Found:** 2026-12-23, by the third adversary review of the NFS write buffers. Established by reading;
the reproduction is owed as the first step of the fix.
**Severity:** High. Acknowledged data can be lost with one node (I-L5, I-CS1).
**Applies to:** S3 PUT, native writes, NFS and FUSE; replication (clusters of 2 to 5 nodes) and erasure coding
(6 or more).

## With replication

1. `ClusteredChunkStore::write_chunk` writes the local copy first, then asks the peers. If too few answer it
   returns `QuorumLost` and leaves the local copy, with refcount 1.
2. A chunk's id follows from its content, so a retry has the same id.
3. The gateway asks `try_increment_if_exists` before it writes a chunk, and the cluster store answers from the
   local store alone. It finds the copy, and no peer is asked. The write is acknowledged.
4. The chunk counts as "not new", so the delta makes no `cluster_chunk_state` row for it. The
   under-replication scrub reads only those rows, so it never repairs the chunk.

## With erasure coding

The node that made the first attempt registers a chunk only after its quorum, so a retry there is right. A
peer is not: it stores fragment 0 as an ordinary chunk (`handle_put_fragment`), and the fragments stay when
the quorum fails. A retry through that peer finds the chunk, asks nobody and is acknowledged, with fewer
fragments than it takes to read the object. It is lost although no node is.

## In both

A second write of the same content that runs while the first still waits for its peers takes the same way.
A chunk that reached its quorum, but whose delta failed, is safe but also gets no row on the retry.

`upload_part` always asks the peers, but on a retry its chunk is "not new" and gets no row either.

## Suspected beside it: a delete in one bucket leaves another bucket's object with one copy

Read, not run. A chunk's id is the same in all of a tenant's namespaces, but its row is kept per shard, and each
namespace has a shard of its own. An object in bucket B with the content of one in bucket A is a duplicate:
the peers are not told, and B's shard gets no row. Deleting A's object takes the row in A's
shard to zero, and `delete_distributed` makes every peer give up its only reference. B's object then
has the copy of the node that took both writes, and no row to repair it from. If a three-node
test shows it, it contradicts I-C2 too.

## What it contradicts

This contradicts the I-L5 row in `specs/architecture/enforcement-map.md`: its bridge assumes that a chunk
is referenced only after its gate said "durable". The row is WIRED, not ENFORCED, until this is fixed.

**Default (architect):** a chunk that is present locally counts as stored only once this node has seen it reach
its quorum. A fragment that came from another node is no such evidence. Without it, after a
restart for example, the write goes to the peers again.

**To settle before building it:**
- A chunk written again is "new" to the delta, so it can get a row in a second shard. Two rows count their
  references apart, and the one that reaches zero first deletes the fragments, as in the section above.
- With erasure coding, a second attempt seals the content with another nonce. Fragments of two attempts must
  not be mixed in one object.
- Every failed attempt adds one to the local refcount.
- `ChunkError::QuorumLost` should become `ServiceUnavailable`, so that S3 answers 503 and NFS keeps the
  client's data and asks it to come back. It was built and taken out again, because it leads clients
  into this fault. `upload_part` does not use the same mapping.
- A test's fake store must keep the local copy when the quorum fails, as the real one does.
