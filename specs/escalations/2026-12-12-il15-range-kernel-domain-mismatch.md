# I-L15's verified kernel cannot be the shipped decision: `u64` vs `[u8; 32]`

**Raised by**: implementer, Phase 18e
**Date**: 2026-12-12
**Goes to**: architect (kernel domain), analyst (I-L15 wording)
**Status**: settled 2026-12-25. The shipped check decides by two proven functions over all 256 bits (`shard_range_kernel.rs`, unit 26; how the keys are cut into words is tested, not proven); see "What settled it".

## Summary

`shard_topology_kernel::key_in_shard_range_u64` is the Anneal-verified
predicate for I-L10 / I-L15. It takes `u64` key prefixes. Production hashed
keys and shard ranges are `[u8; 32]`. **Wiring the kernel as the shipped
decision would introduce a false-rejection bug**, so Phase 18e did not wire
it. The real defect it was supposed to guard has been fixed at full width
instead, and the kernel stays allowlisted with this escalation named inline.

The plan lists `key_in_shard_range_u64` among the five items that are
"genuinely cheap, just wire it". It is not one of them.

## Evidence

`shard_topology::compute_shard_ranges` subdivides the 256-bit key space
uniformly, filling **all 32 bytes** of each boundary. For three shards the
first boundary is `0x55` repeated 32 times.

Take a key sharing that boundary's leading 8 bytes but lower in byte 8:

```
boundary = 5555555555555555 5555...55
key      = 5555555555555555 0055...55
```

- Full 256-bit (what `route_to_shard` does): `key < boundary`, so the key
  belongs to the **lower** shard and that shard must accept it.
- `u64` prefix (what the kernel sees): `key_prefix == range_end_prefix`, so
  for a non-final shard `key_prefix < range_end` is **false** → reject.

The verified predicate would make a shard refuse a write the router had just
assigned to it, with no other shard willing to take it. Reproduced
arithmetically against the real boundary algorithm; the collision needs the
top 8 bytes of a hash to match a boundary exactly, so it is rare per write
(~2⁻⁶⁴ for a uniform hash) and permanent for any key that hits it.

## What landed instead

`kiseki_common::shard_range::key_in_shard_range_bytes32` — the same rule at
full 256-bit width, in `kiseki-common` because the two callers are in crates
that may not depend on each other (`kiseki-log` carries `kiseki-control` as
a dev-dependency only; the log layer sits below the control plane).

It fixes a real, separate defect found while investigating:
`OpenRaftLogStore::append_delta`'s docstring claimed it "pre-checks
maintenance mode and key range", and **no append entry point on the Raft
path checked the range** — the state machine stores `range_start` /
`range_end` from `UpdateShardRange` and never read them. An out-of-range
delta was committed through consensus and replicated, while the single-node
`MemShardStore` rejected the identical request (`store.rs:333`). The window
that matters is post-split, where `split_shard` narrows ranges and a client
on a stale topology map writes to the wrong half. All six append entry
points now share one pre-check.

## Ask

1. **Append a 256-bit predicate in Phase 19** (`key_in_shard_range_bytes32`,
   3 conjuncts: below-start, final-shard tail, exclusive upper bound) to
   `shard_topology_kernel.rs`, prove it, and make the `kiseki-common` body a
   call to it. Then delete the allowlist line. This is the only route by
   which the shipped decision becomes the proven one.
2. **Decide the fate of `key_in_shard_range_u64`.** Per the standing "no
   removals" rule it stays, but it is now a predicate with no reachable
   domain: nothing in production carries `u64` keys. It should either be
   documented as superseded or given a caller that genuinely works in `u64`.
   It must not be left looking like the live rule.
3. **I-L15's wording** should state the key width. The invariant is
   satisfiable at either width and the spec does not say which, which is how
   a `u64` predicate came to stand for a 256-bit rule.

## Relation to 19e

This is the same failure shape as the S2 / `SatisfiesING22NextInode` finding:
a predicate whose witnesses cannot exercise the boundary that matters. Here
it is structural rather than accidental — a `u64` predicate *cannot* witness
a 256-bit boundary. The boundary-witness check proposed in Phase 22b would
not have caught this one; a **domain** check would. Worth adding: every
`Satisfies*` predicate's argument widths should match the production types
of the values it is claimed to govern.

## What settled it (2026-12-25)

1. `kiseki_common::shard_range_kernel` has the rule in two proven functions: `key_before` orders two keys as four 64-bit words, `key_in_range`
   puts the two comparisons together. `key_in_shard_range_bytes32` only cuts the keys into words. The router, the log's check and the cut of a
   split all call it. It is a module of `kiseki-common`, not of `shard_topology_kernel.rs`: `kiseki-log` cannot depend on `kiseki-control`.
2. `key_in_shard_range_u64` stays as it is, without a caller and on the allowlist: it compares eight bytes and is not the rule.
3. The width is in `I-L17`'s kernel. `I-L15`'s text does not need it: it says where the map is kept.
