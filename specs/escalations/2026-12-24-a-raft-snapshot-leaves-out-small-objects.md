# A Raft snapshot leaves out the bytes of small objects

**Status:** open. Found 2026-12-24 by the adversary review of GH #540; older
than that change. Read in the code, not run.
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

## What to do

- The snapshot, or a transfer beside it, has to carry the payloads the shard's
  live rows refer to. `GH #220` limits the size of a snapshot, so a transfer
  in pages beside the shard base (ADR-040 §D6.2) is the likelier shape.
- First a failing test: a member away past the purge point, small objects
  written meanwhile, read through it when it is back.

Until then `docs/admin/configuration.md` names the gap at
`KISEKI_PRUNE_MEMBER_WAIT_S`.
