# A Raft snapshot leaves out the bytes of small objects

**Status:** resolved 2026-12-24 (built as below). Found 2026-12-24 by the adversary review of GH #540; older
than that change. **Reproduced 2026-12-24** on real servers: a follower that
was away for 400 small writes, on a cluster that snapshots every 5 entries,
came back by snapshot and answered 500 "chunk not found" for an acknowledged
object (`multi-node-raft.feature`, "A node that catches up by a Raft snapshot
has the bytes of small objects").
**Severity:** high (durability). **Breaks:** `I-SF5`, and with it clause (D)
for the objects concerned once the nodes that hold the bytes are gone.

## What happens

A small object's sealed bytes travel in the Raft log and each replica writes
them to its own small-object store when it applies the entry. The key is the
chunk id (`crates/kiseki-log/src/raft/state_machine.rs`,
`apply_one_incorporate`, and the `ChunkAndDelta` arm).

`snapshot_bytes` reads back only what is stored under
`derive_inline_key(hashed_key, sequence)`, which is a delta's own payload. The
entries under a chunk id are in no snapshot. They are in no shard base either
(`ShardBase`), and nothing fetches one from another node: a read that misses
the small-object store goes to the chunk store, which has no fragment of such
an object.

So a member that is away for more log entries than the leader keeps catches up
by a snapshot. It then has the object's row and not its bytes.

## What follows

- A read of such an object through that node fails; the other nodes answer.
- The object has fewer copies than its shard has members, and nothing makes a
  new one. If the members that applied the entry are lost one at a time, each
  replaced or returned by a snapshot, the bytes are gone, although no more
  than one node was ever missing.
- A learner added to a shard whose log was purged starts the same way, so a
  drain can do this without any failure.

## What was built (architect defaults, 2026-12-24)

The snapshot stays as it is, because GH #220 limits its size. The receiver
fetches what it lacks:

- **A mark** (`crates/kiseki-log/src/payloads.rs::PayloadMark`). Before a node
  keeps anything of another member's snapshot, it notes on disk, per shard, up
  to which delta payloads may be missing. It does the same when its
  small-object store refuses a payload at apply.
- **Repair** (`crates/kiseki-server/src/payload_repair.rs`). Once the node has
  the rows of every delta up to the mark, it looks for each of their chunks in
  its small-object store and asks the other members for those it lacks. A
  chunk of which the chunk store has a copy too is asked for as well: that copy
  can be reclaimed while the small object lives, because small objects are not
  counted there.
- **When the mark goes.** When nothing is missing, or when no other member can
  have what is missing: one that lacks nothing itself, with a log at least up
  to the mark, was asked, or every other member was. A dead member therefore
  does not hold up a drain for ever. What nobody has is logged as an error.
- **Reads.** While the mark is there, a read that finds a chunk in neither
  store asks the members, and the answer is kept.
- **Membership.** A node with the mark does not count as a holder of the
  shard's base (`RaftShardStore::base_holders`), so a drain does not rely on it
  (`I-SF3`, `I-N3`).
- **To see it:** `GET /cluster/shards/{id}/leader` gives
  `small_objects_missing_upto` (`null` when nothing is) and
  `small_objects_fetched`.

`I-SF5` said that snapshots include inline content; it now says that every
member gets it, by whichever way.

An installed shard base needs no mark: such a member still applies the log
entries, and they carry the payloads.

## Adversary review (2026-12-24)

Nine findings. Fixed: `SealedLog` did not pass the question on, so in a server
no read asked anyone; the mark could be removed while the snapshot was still
being installed; a chunk with a copy in the chunk store was skipped; a payload
that was not stored at apply left no mark; a member that hangs was asked again
for every batch; the scenario did not show that a snapshot was needed. Decided:
bytes that nobody has do not keep the mark (above).

**Left, older than this change:**

- (medium) The payload channel, like the shard base's and all of the shard Raft
  listener, has no TLS and no caller check of its own: whoever reaches the port
  and names a hosted shard can read sealed payloads of the whole node.
- (low) A node whose small-object store is lost while its Raft directory is
  kept has no mark, and lacks the bytes.
- (low) No code deletes a small object's bytes with the object: every delete
  uses the key of a delta's own payload.
