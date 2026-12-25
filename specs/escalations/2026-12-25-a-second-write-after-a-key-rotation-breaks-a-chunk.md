# A second write after a key rotation breaks an EC chunk

**Status:** open. Raised 2026-12-25, adversary review of the grown-cluster change.
**To:** architect, implementer.
**Severity:** high. Acknowledged data cannot be read (clause (D)). It blocks
I-L5 from ENFORCED.
**Older than that change:** the review ran it on `main` (`2bcc7bc0`) and on the
branch, in process, with the same result.

## The plain case: no node is away

On six or more nodes: store an object, delete it, rotate the system key, store
the same content again. The new object is acknowledged and cannot be read. Run
2026-12-25 on the stores and handlers that ship, six in one process, the
fragments freed in between: the read gives the new bytes with the key epoch,
nonce and tag of the old ones.

A fragment's record has no crypto fields. They are in a side table per node and
chunk (`ChunkEnvelopeRegistry`, on disk `envelope_meta`), and there the first
entry wins, "every fragment of the same chunk carries identical crypto". That is
wrong after a rotation, and nothing ever removes an entry, not when the chunk is
freed either.

## What happens when a node is away

A chunk's id comes from its content and does not depend on the system key's
epoch. Its ciphertext does. So after `rotate_system` the same content gives other
bytes under the same id.

A second write of content that is held everywhere stores nothing. If it is *not*
held everywhere, because one node is away or one fragment is lost, the writer
seals the content under today's epoch and sends six fragments
(`ClusteredChunkStore::write_chunk_ec`). A node that has a fragment replaces it
(`write_fragment_in_pool`). A node that is away keeps the old one.

The reader takes any four fragments (`read_chunk_ec`). It cannot tell the two
sets apart, mixes them, and the result does not decrypt. If fewer than four new
fragments arrived and fewer than four old ones are left, neither set is whole.
The first object, which was acknowledged long ago, is lost with the second.

On `main` one more thing helps it: the node that has fragment 0 keeps the old one
always, so no node has to be away.

Whole copies are not affected: each has its own key epoch, nonce and tag, and a
reader takes one copy.

## What a repair needs

1. A write never makes a set worse that can be read.
2. A reader never mixes fragments of two sets.
3. A fragment and its crypto fields are stored, replaced and freed together.

The key and the nonce are derived from the epoch and the chunk's id (ADR-044), so
the epoch alone tells the sets apart.

## Options

- **A.** The writer seals a second write under the epoch that the holders have.
  The bytes are then the same, and a node that has its fragment has nothing to
  replace. The nodes must say which epoch their fragment is of, and the old key
  must still be there. It is, as long as anything is stored under it.
- **B.** A node keeps both sets, each fragment with its epoch, and the reader
  takes four of one set. It costs the space twice, and both must be freed.

Default (architect, the owner may reverse): A, and in the reader also the rule
that it takes fragments of one epoch only. For 3, the crypto fields go into the
fragment's own record, and the side table goes away. That also closes two older
points about it: it is never synced, and an answer without crypto fields (zeros)
is taken for the chunk's.
