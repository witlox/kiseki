# A second write after a key rotation breaks an EC chunk

**Status** (2027-01-02): **closed.** Merged as #599.

**Earlier status:** fixed on branch `parity/i-l5-key-epoch`, option B, 2026-12-25; not
merged yet. Raised 2026-12-25, adversary review of the grown-cluster change.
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

A second write of content that is held everywhere stores nothing, if it goes
through the node that wrote it first: only that one has a record of the chunk. If
it goes through another, or the content is *not* held everywhere, because one node is away or one fragment is lost, the writer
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

## Decision (architect, 2026-12-25, the owner may reverse): B

The first default was A. It does not hold when two nodes write the same content
at the same time. Each asks the holders for their key epoch, finds none or
different answers, and seals under its own. Their fragments then replace each
other's, and a write that was acknowledged can end with too few of its own. To
prevent that, all nodes of a chunk would have to agree on the epoch before a
fragment is stored. B needs no agreement: a write only adds.

What B is:

- A *set* is the fragments of one ciphertext of a chunk. Its name is the
  ciphertext's authentication tag, not the epoch.
- A fragment's record has the nonce, the tag, the epochs and the wrapped key
  material. They are stored and freed with the fragment. The side table is gone.
- A node keeps a fragment of each set it was sent. A write replaces a fragment
  of its own set only. When the chunk is freed, all of them are.
- A reader takes fragments of one set. If the newest ones are not enough, it asks
  each node which sets it has, and takes the one with the most fragments. If too
  many of those cannot be read, it takes the next one.
- The question whether a chunk is held counts each set for itself. The scrub and
  the drain repair the set with the most fragments.

Cost: content that is written again after a rotation, through another node or
while it is not held everywhere, takes its space once more, until it is freed.
That is once per rotation. Owed, two things:

- a node that has no record of a chunk, but finds that it is held, takes that as
  "stored already" (default). It then need not write it. What a record on that
  node is needed for has to be looked at first;
- the scrub frees sets that are not needed.

## Review (adversary, 2026-12-25)

No critical or high finding. 1500 random steps with three epochs, up to four nodes
away, scrubs and lost disks broke nothing. Found and fixed: the reader did not
look for an older set if the first round brought fewer than four fragments, and
tried one set only, so that broken fragments of a set nobody needs could hide a
good one; no test had a set cross the wire; `bridge_I_L5` had one minimum per chunk for all
time. Left as it is: the repairer asks anew which set to take. Refusing when a
source is silent stopped every drain while a node of the row was gone.
