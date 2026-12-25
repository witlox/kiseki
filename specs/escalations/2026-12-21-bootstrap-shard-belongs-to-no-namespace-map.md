# The bootstrap shard and its split children belong to no namespace map

**Status:** settled by architect default, 2026-12-25 (I-L17, ADR-033 §3a). The
bootstrap shard is not split, so it has no children, and the registry
(`unmapped_shards`) is gone. It is in no map; `default` is the one namespace
that lives without one. Raised by the architect pass on the D41 split payload
(2026-12-21). What follows is the state before.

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

## A consequence found later (2026-12-24, adversary review for I-V2)

The bootstrap *namespace* (`default`) is stored in the bootstrap shard and has
no map either. An S3 `PUT /default` made one, with a new shard, after files
were already in shard 1. From then on a file's later entries went to another
shard than its Create, and nodes could differ about it. **Architect default:**
the control plane refuses a map for `default` (it answers that the namespace
exists), so what is in it stays in shard 1. Option 1 above would have to seed
the map before anything is stored, with shard 1 in it.

A split of shard 1, which `SplitShard` allows while the shard is empty, leaves
the upper half of `default`'s names without a shard that takes them: shard 1
refuses them (`KeyOutOfRange`) and nothing routes to the child. **Architect
default:** stays so until I-L17 (#338) is built. Routing `default` to the child
before the cut-over is atomic would put one name in two shards (I-V2).

## Consequence until settled

The architect default keeps bootstrap-lineage splits working. They live
in the control state as `unmapped_shards` and are refused for any other
map-less source. That is a refinement of I-L15, not yet written into it.
