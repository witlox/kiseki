# A cluster that has grown does not find its chunks

**Status:** open. Raised 2026-12-25, adversary review of the I-L5 change.
**To:** architect, implementer.
**Severity:** high. Acknowledged data cannot be read (clause (D)), and a write
can be acknowledged on too few usable fragments (I-L5), after a step that the
administrator's manual describes ("Adding a node": restart every node with a
longer `KISEKI_RAFT_PEERS`). The bytes are still on the disks.
**Reproduced:** 2026-12-25, in process, 40 chunks of 512 bytes written with the
durability defaults of the smaller cluster and read with those of the larger
one, all nodes up:

| Nodes | Chunks that cannot be read |
|---|---|
| 5 → 6 | 40 of 40 |
| 6 → 7 | 14 of 40 |

Not run on real servers.

## What happens

A node computes how a chunk is stored, and where, from today's list of nodes:

- **How:** `kiseki_chunk_cluster::defaults_for` gives three whole copies for 3 to
  5 nodes and EC 4+2 from 6 nodes on. The runtime sets it for the whole store,
  not per chunk. After 5 → 6 a read asks for six fragments of a chunk of which
  whole copies are stored, and does not try a whole copy.
- **Where:** `ClusteredChunkStore::ec_placement` hashes over the nodes. With a
  seventh node, some chunks get another set or another order, and fragment `i` is
  asked of a node that has another one.

The row of the chunk (`ClusterChunkStateEntry::placement`) says where it was put.
Only a row that a drain changed reaches the read path (`PlacementOverrides`).

## The write that is acknowledged on too little (found by reading, not run)

After 5 → 6 the same content is written again. `held_durably` says no, so the
fragments are sent. A node that has the whole copy takes fragment 0 for a chunk
it has already (`handle_put_fragment` calls `write_chunk`, which only counts one
reference more), drops the bytes and answers that it stored them. That answer
counts for the quorum of 4.

## Default (architect, the owner may reverse)

- How and where a chunk is stored is a property of the chunk. Its row says both,
  and a read, a repair and a second write of the same content go by the row.
- A node keeps in memory only the chunks whose row differs from what it would
  compute, as for a drain. A cluster that never grew pays nothing.
- A chunk without a row (its write is on its way) goes by the computed place.
- A node that has a whole copy and is sent fragment 0 stores the fragment, or
  refuses. It does not answer that it has it.
- What was stored before the growth stays as it is. To store it again in the new
  way is another step.

Until that is built, I-L5 is not ENFORCED.
