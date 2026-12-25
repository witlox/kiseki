# A cluster that has grown does not find its chunks

**Status:** closed 2026-12-25, built as in "Default" below. Raised the same day,
adversary review of the I-L5 change.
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

On real servers, the same day: an object of 1 MiB written on five nodes, a sixth
added as the manual says, and a read by S3 answers 500. The scenario "A cluster
that has grown from 5 to 6 nodes still finds its objects" shows it.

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

## Built

The living rows of all shards feed each node's index (`PlacementOverrides`): on
apply, at the start, and after a snapshot. The number of nodes in the row tells
the form (`kiseki_chunk_cluster::stored_as`). A read, the question whether a
chunk is held, a second write, the repair and the drain go by it. A row that
died takes the place where its content is written anew.

A whole copy has its own index (`kiseki_chunk::WHOLE_COPY`), so a node that has
one stores a fragment 0 beside it, and the other way round. This replaces "or
refuses" in the default above.

The first version kept one number for both forms and told them apart by length.
Its adversary review found, each of them run:

1. A node refused a fragment 0 that it had, also in a cluster that never grew: a
   second write with two nodes away was refused.
2. A dead row that named nodes which are gone made its content unwritable.
3. The place was looked up once for the bytes and once for the row, and could
   change in between.
4. The index kept a place that no row said any more: after a snapshot, and when
   the content had rows in two shards.
5. The writer's own node counted a dedup record without bytes, or a fragment, as
   its whole copy.
6. The held question and the scrub counted fragment 0 as a whole copy, and the
   repair spread it.

One number per form, only living rows, per shard, and one look per write remove
all six. Each has a test in `changed_cluster_tests.rs`, `placement_overrides.rs`,
`state_machine.rs` or `cluster_chunk_state.rs`.

The review of that version found no lost data, and nothing that is worse in a
cluster that never changed. What it did find, each run in process:

1. A read failed as soon as the row died, although the bytes stay for 300 s.
   **Fixed:** a read tries more places than a write (ADR-005).
2. With two living rows a read tried only the first. **Fixed** by the same.
3. A whole copy goes to every node, any two answers count, and the row names three
   nodes. A read asks the nodes of the row first now. **Fixed** in the change after
   that one: only the nodes of the row get a copy, and only they count.
4. A multipart upload looks twice for the place of a part. If an older object with
   the same content is deleted in between, the completion says that a part must be
   sent again. **Open**, low.
5. A relocation that a drain planned for the old form is applied to a row that was
   written anew in the other form. The slot then names a node without that
   fragment until the scrub repairs it. **Open**, low. Default: the command says
   how many slots the row had.
6. Holds and references of a record without bytes had no test. **Tested** now. On
   the way: the collection of such a record took its bytes off the pool's count,
   although they were never on it. **Fixed.**

The first review also found an older fault that is not about growth:
`2026-12-25-a-second-write-after-a-key-rotation-breaks-a-chunk.md`.

Not built: from 1 node to more (another kind of log, not supported), moving old
chunks to new nodes, and storing them again in the new form. Content whose
living row names nodes that were taken away without a drain cannot be written
again until its objects are deleted.
