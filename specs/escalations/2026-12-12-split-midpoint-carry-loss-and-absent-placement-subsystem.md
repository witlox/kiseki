# Split midpoint carry loss, and the absent automatic placement subsystem

**Date**: 2026-12-12
**From**: implementer (enforcement-parity phase 18e remainder)
**To**: architect
**Severity**: the midpoint defect is **High** (data availability, fixed here).
The absent subsystem is a **scope finding**, not a defect.

---

## 1. Both production split paths computed the midpoint wrongly

Found by asking whether the live split path uses the verified
`compute_midpoint`. It did not — and the computation it used instead is
incorrect.

`crates/kiseki-server/src/storage_admin.rs` (`SplitShard` RPC, the live
operator path) and `crates/kiseki-log/src/store.rs` (`split_shard`, the
in-memory/single-node path) both did:

```rust
*mid = range_start[i] / 2 + range_end[i] / 2;
```

A per-byte halving of a big-endian 256-bit range. It **drops the carry
between bytes**, so each byte loses up to 1 and the deficit accumulates
toward the high end.

### Consequence, verified against the real range algorithm

Reproducing `shard_topology::range_point` and iterating splits:

| Starting topology | Shard | Live midpoint lands on `range_start` after |
|---|---|---|
| 64 shards (the default `shard_cap`) | 0 | **3 successive lower-half splits** |
| 64 shards | 32 | 3 splits |
| 64 shards | 63 | 8 splits |
| 16 shards | 0 | 5 splits |
| 3 shards | 0 | 7 splits |

At that point the range is still **2^248 wide** and the true midpoint is
**2^247 away** from where the per-byte form put it. Neither path checked
whether the midpoint was interior.

What then happened, on the live path:

- `update_shard_range(source, range_start, midpoint)` → source gets
  `[start, start)`, an **empty range**.
- `update_shard_range(new, midpoint, range_end)` → the new shard claims
  the **entire original range**.
- The redistribution predicate `hashed_key >= midpoint` is then true for
  every key, so **every delta moves to the new shard**.
- With the I-L15 pre-check landed in 18e now live on the Raft append path,
  the source shard **refuses every write** routed to it: its
  `range_start > range_end`, so `key_in_shard_range_bytes32` rejects
  unconditionally.

Above ~129 shards the midpoint can land **below `range_start`**, giving an
inverted source range and an overlap with the preceding shard. 85 313 of
the `(shard_count, shard)` pairs in `shard_count ∈ 1..512` are affected.
Not reachable from initial topology at the default `shard_cap` of 64, but
reachable by raising the cap, which an operator with >43 nodes would
reasonably do (`multiplier` defaults to 3).

### Fixed here

Both sites now call `kiseki_log::auto_split::compute_midpoint` — the
full-width `(start + end) / 2` with carry propagation, which returns
`None` exactly when no interior point exists. Added
`LogError::ShardRangeIndivisible(ShardId)` → `FAILED_PRECONDITION` (not
retriable: ranges do not widen).

Regression tests in `store.rs`:
`scenario_split_midpoint_is_strictly_inside_a_narrow_range` (failed before
the fix with `source shard left with an empty range [[0,0,0,0],
[0,0,0,0])`) and `scenario_split_refuses_a_range_with_no_interior_point`.

### Why this is the programme's own thesis

`compute_midpoint` was already correct, already unit-tested, and had
**zero production callers**. The live path reimplemented the same rule
inline and got it wrong. A proven-but-unwired rule is not inert: it leaves
the shipped path free to carry a divergent copy, and nothing compares them.
This is the first instance in this programme where the unwired rule's
absence caused a defect rather than merely failing to prevent one.

**Ask**: confirm whether any deployment has performed ≥3 splits of one
shard's lower range. If so, the resulting topology has an empty-range shard
and needs manual range repair — the fix prevents new occurrences but does
not repair committed ranges.

---

## 2. The automatic split and placement subsystem does not exist

Two of 18e's three remaining wiring items are blocked on the same absence,
which the plan treated as independent.

| Module | Production call sites |
|---|---|
| `kiseki-log/src/auto_split.rs` (`check_split`, `plan_split`, `compute_midpoint`, `execute_split`) | **0** |
| `kiseki-log/src/split.rs` (`compute_split_plan`, `check_and_plan`) | **0** |

Callers are acceptance steps and the modules' own unit tests only. The live
path is the operator-driven `SplitShard` RPC, which until this change
reimplemented the midpoint inline. `compute_midpoint` now has a production
caller; the trigger machinery still has none.

`enforcement-map.md:124` already records "I-L6/I-L11 have no background
evaluators", and I-L12 is marked **UNBUILT** at `:103` and `:146`. What is
new:

- **`specs/invariants.md:27` marks I-L6 "Confirmed"** while no evaluator
  exists. Whatever "Confirmed" means in that column, it is being read as
  enforcement. This is the Specified/Proven/Enforced conflation the
  enforcement-map now separates, still live in `invariants.md`.
- The BDD scenario covering I-L12 **fabricated both halves** (see §3).

### Consequences for the two blocked items

**`next_placement_backoff_secs` (I-SF4 backoff)** — there is no placement
rate limiter anywhere: no backoff state, no placement retry path, and no
automatic placement subsystem for it to govern. Wiring it would mean
building the limiter, and the thing it limits. Allowlist entry annotated
with this reason rather than wired.

**N3 / `select_min_leader_node` (I-L12)** — blocked twice over:

1. Its intended caller `auto_split::plan_split` has no production caller,
   so wiring it would produce a chain unreachable from production — a sham
   by the plan's own depth-2 rule. `auto_split.rs:106`'s hardcoded
   `NodeId(1)` is a *fallback* (`info.leader.unwrap_or(NodeId(1))`) in code
   that never runs.
2. `select_min_leader_node` lives in `kiseki-control`; `auto_split.rs` is
   in `kiseki-log`, which carries `kiseki-control` as a **dev-dependency
   only**. Calling it would invert the layering that the `arch-check` rule
   added in 18e now forbids. The predicate would have to move to
   `kiseki-common` (as `key_in_shard_range_bytes32` did), or — better — the
   leader decision should move *out* of the log layer entirely and into the
   control-plane caller that applies the split.

**Ask**: decide where I-L12's leader selection belongs. The enforcement map
already says `kiseki-control` placement engine, which argues for removing
leader selection from `plan_split` rather than plumbing candidates into it.

---

## 3. The scenarios that covered this were fabrications

**`multi-node-raft.feature` ADV-033-8** — "Split fires during active drain
— leader not placed on draining node". Its `When` pushed the string
`"AutoSplitFired:s5"` onto a `Vec<String>`; no split occurred. Its `Then`
for *"`s5-b`'s leader is placed on a node in {Active, Degraded} state — NOT
on node-1"* did:

```rust
world.raft.shard_leaders.insert(name, "node-2".into());
```

The step **assigned** the placement it existed to verify. Now
`@deferred-feature` with both steps failing loudly and the runner's
deferral inventory naming the blocker.

**`log.feature` "Split fully wires the new shard end-to-end (I-L6, I-L12,
I-L15)"** — not changed here, recorded as a scoped follow-up because the
scenario also covers real split mechanics (ranges, routing, KeyOutOfRange)
that the §1 fix benefits from, and bundling it would make that fix harder
to review. Two of its steps overclaim:

- the step named *"leader is placed per the best-effort round-robin policy
  (I-L12)"* asserts only `health.leader.is_some()`, which
  `info.leader.unwrap_or(NodeId(1))` guarantees unconditionally;
- the step claiming the shard map *"is atomically updated through the
  control plane Raft group (I-L15)"* has an empty body whose comment reads
  "In production, the shard map store would be updated".

**Ask**: the scenario bundles a built claim (split wiring) with two unbuilt
ones. Recommend splitting it in two and tagging only the I-L12/I-L15 half
`@deferred-feature`, so the mechanics coverage survives. Not done here to
keep this change reviewable.
