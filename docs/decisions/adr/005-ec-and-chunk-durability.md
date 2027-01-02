# ADR-005: Erasure Coding and Chunk Durability

**Status**: Accepted
**Date**: 2026-04-17
**Context**: I-C4, escalation point 10

## Decision

EC parameters are per affinity pool, configured by cluster admin.

### Default profiles

| Pool type | Strategy | Rationale |
|---|---|---|
| fast-nvme (metadata, hot data) | EC 4+2 | Balance of space efficiency and rebuild speed |
| bulk-nvme (cold data, checkpoints) | EC 8+3 | Higher space efficiency for bulk data |
| meta-nvme (log SSTables, key manager) | Replication-3 | Lowest latency for consensus-critical data |

### Phase 16a default — Replication-3 below 6 nodes

EC X+Y requires ≥X+Y distinct failure domains (I-D4). A 3-node
cluster cannot satisfy EC 4+2 (needs 6 distinct nodes) or EC 8+3
(needs 11). Phase 16a ships **Replication-3 as the only durability
strategy** until the per-cluster-size defaults table lands in 16b:

| Cluster size | 16a default | 16b candidate |
|---|---|---|
| 1 node | local-only (no replication) | unchanged |
| 2 nodes | Replication-2 (no quorum — read-only HA only) | unchanged |
| 3-5 nodes | Replication-3 | EC 2+1 (storage-efficient) or stay Rep-3 |
| ≥6 nodes | Replication-3 | EC 4+2 (matches the original default) |

Replication-3 pays a 3× storage tax vs EC 4+2's 1.5×, but for
small/medium clusters that's the price of correctness. See
`specs/implementation/phase-16-cross-node-chunks.md` for the
ClusteredChunkStore + ClusterChunkService design.

### A chunk keeps its form and its place (2026-12-25, architect default)

The table above says how a *new* chunk is stored. How and where a chunk is
stored is a property of the chunk: its row in `cluster_chunk_state` lists the
nodes of its slots, and the number of slots tells the form (3 slots: whole
copies, 6: EC 4+2). A read, a repair, a drain, and a second write of the same
content go by the row, not by today's number of nodes. So a cluster can get
more nodes, or fewer, and still finds what it stored before. Until 2026-12-25 it
did not (`specs/escalations/2026-12-25-a-grown-cluster-does-not-find-its-chunks.md`).

- A node keeps in memory the living rows that differ from what it would compute,
  per shard. In a cluster that never changed there are none. If the rows of
  several shards say different places, each of them is right: a row's place had a
  quorum, and nothing of a chunk is freed while one of its rows lives.
- To a write a dead row says nothing. Its bytes can be gone, and so can its nodes.
- A read may look anywhere, because a chunk's id says what it must find. It tries
  the places of the living rows, then the computed one, then the place of the row
  that died last. The last one for 10 minutes, longer than the grace period of
  300 s in which nothing is freed. So a reader that is slow, or behind the log, can
  finish.
- A chunk without a living row, whose write is on its way, goes by the computed
  place.
- A write looks once where a chunk belongs. It sends the fragments or the whole
  copies there and nowhere else, asks there whether they are held, and says that place in its row. A multipart upload looks
  when a part is sent and again when it is completed. If the place changed in
  between, the completion asks for the part once more.
- Until 2026-12-25 a whole copy went to every node, and the answers of any
  `min_acks` of them counted, though the row names three. On 4 and 5 nodes a chunk
  could so have its quorum on nodes that its row does not name, where no scrub and
  no drain looks for it. A node outside the row that writes a chunk has none of its
  bytes now and reads it from the others, as with EC. New content whose row has two
  nodes that are away cannot be written on 4 and 5 nodes until one is back. With two
  of five away that is 3 rows of 10. It was acknowledged before, on copies that no
  scrub looked for.
- A whole copy has its own index on the wire and in the store (`0xFFFFFFFF`), and
  a node can have both that and fragment 0 of the same chunk. Until 2026-12-25
  both were number 0, and a node that had the one said it had the other.
- A node can have fragments of two ciphertexts of a chunk, because the same content
  that is stored again after a rotation of the system key has the same id and other
  bytes. They are different *sets*, named by the ciphertext's authentication tag. A
  fragment's record says what it was sealed with. A write never replaces a fragment
  of another set, and a read, a repair, and the question whether a chunk is held go
  by one set (`specs/escalations/2026-12-25-a-second-write-after-a-key-rotation-breaks-a-chunk.md`).
- Any new profile must have its own number of slots, or the row must say more.
- Old chunks are not moved to new nodes and not stored again in the new form.
  *Decided 2027-01-02, not built (Phase 32, steps 20 to 22):* a piece of an old chunk may move to a node that was added, in the form that the chunk has: copied and checked first, then the row is changed,
  then the old piece goes by `I-C10`. And who reads goes by the place in the row alone, never by a computed one, as nodes that began before and after the cluster grew compute different places.
- Not solved: content whose living row names nodes that were taken away without a
  drain cannot be written again (the write is refused) until its objects are
  deleted.

### Chunk-RDMA alignment (C-ADV-3)

Content-defined chunking produces variable-size chunks. For RDMA:
- Chunks are stored with 4KB-aligned padding on disk
- RDMA scatter-gather lists map logical chunk boundaries to aligned physical blocks
- One-sided RDMA transfers use pre-registered memory regions at 4KB alignment
- Padding overhead is bounded: max 4KB per chunk, typically <1% for chunks >256KB

## Consequences

- Pool-level EC config means all chunks in a pool share the same protection level
- Changing EC parameters requires re-encoding existing chunks (background process)
- RDMA alignment adds trivial storage overhead but enables zero-copy transfers
