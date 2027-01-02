# A chunk write that is tried again after it lost its quorum is acknowledged without one

**Status** (2027-01-02): **closed.** Merged as #564; tests
`a_replicated_write_that_is_tried_again_gets_its_quorum` and
`an_erasure_coded_write_that_is_tried_again_elsewhere_gets_its_quorum`. No record of the
second review was found.

**Earlier status:** FIX BUILT on `fix/retried-chunk-write`, second review owed. All forms below were reproduced first.
What was built is in `specs/implementation/enforcement-parity.md`, "I-L5: a chunk write that is tried again gets
its quorum" and "I-C2: each node frees its own copy".
**Found:** 2026-12-23, by the third adversary review of the NFS write buffers.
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

## Beside it: a delete in one bucket leaves another bucket's object with one copy

**Reproduced 2026-12-23**, both ways round, by two `@lemma:I-C2` scenarios in `chunk-storage.feature`.
A chunk's id is the same in all of a tenant's namespaces, but its row is kept per shard, and each
namespace has a shard of its own. The delete lowered the row of the bootstrap shard, whichever shard had
the reference, and at zero `delete_distributed` made every peer drop its copy. The other object was left
with the copy of one node. This contradicts I-C2.

## What it contradicts

This contradicts the I-L5 row in `specs/architecture/enforcement-map.md`: its bridge assumes that a chunk
is referenced only after its gate said "durable". The row is WIRED, not ENFORCED, until this is fixed.

**Default (architect), as built:** a chunk that is present counts as stored only if enough nodes hold it now, which
the node asks them. The first default, "once this node has seen it reach its quorum", was dropped: a
remembered fact goes stale when a peer gives up its copy.

**The points to settle, settled:**
- Two rows in two shards: no row alone frees anything any more; a node looks at all shards.
- Fragments of two attempts fit together under one system key (ADR-003 Rev 2). Across a rotation: #562.
- A failed attempt's extra local reference no longer matters where the log counts references.
- `QuorumLost` is `ServiceUnavailable`, for `upload_part` too. pNFS and FUSE are owed.
