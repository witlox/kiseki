# The bootstrap shard and its split children belong to no namespace map

**Status:** open, analyst. Raised by the architect pass on the D41 split
payload (2026-12-21). Not blocking: the architect default holds these
shards in a replicated registry (`unmapped_shards`) until this is settled.

**Found by:** architect, from code and spec reading. Nothing was run.

## What is wrong

- I-L15 says the namespace shard map lives in control-plane Raft, and
  that splits update it atomically. That implies every shard sits in some
  namespace's map.
- The bootstrap shard (`ShardId(1)`, `runtime.rs:1226`) is in no map.
  System namespaces are not seeded (`runtime.rs:1451`, the #77 decision).
- `SplitShard` splits it, as the BDD suite does, and its children are in
  no map either.

## The question for the analyst

Which namespace owns the bootstrap shard and its split children?

- **Option 1:** seed a one-shard map for it. This interacts with #77, and
  with gateway registration and hydration.
- **Option 2:** amend I-L15 to admit a replicated, map-less registry for
  the bootstrap lineage (the architect default being built).

## Consequence until settled

The architect default keeps bootstrap-lineage splits working. They live
in the control state as `unmapped_shards` and are refused for any other
map-less source. That is a refinement of I-L15, not yet written into it.
