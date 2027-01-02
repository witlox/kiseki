# I-NG22's next-inode predicate echoes the code, and two boundaries were unwitnessed

**Status** (2027-01-02): **partly open.** (b) is closed and (a) stays open by decision.
(c), a counter of inodes that is kept, is not built.

**Earlier status** (2026-12-20): **partly resolved.** (a) remains open by decision;
(b) is closed; (c) is open and unbuilt.

Filed as Phase 19e of `specs/implementation/enforcement-parity.md`. The plan
named this file with the date 2026-12-12; it was not written until Phase 19a
landed.

Unit: `verification/inplace_native_gateway_kernel/` (unit 23).

## (a) `SatisfiesING22NextInode` blesses the wrap — open, by decision

```lean
def SatisfiesING22NextInode (last next : Nat) : Prop :=
  (last < u64Max → next = last + 1 ∧ last < next) ∧
  (last = u64Max → next = 0)
```

I-NG22 says inodes are never reused. The second conjunct copies the Rust
`else { 0 }` branch, so at the one input where the invariant can break, the
predicate approves the reuse. Escalation `2026-12-11-proven-rules-not-enforced.md`
S2 asked for the spec to require fail-closed.

The plan's decision 2 freezes proven predicates, and 19a resolves the conflict
without editing this one:
- `inode_successor_exists` (body 10) is the guard.
- Every production allocator refuses with ENOSPC when the guard is false.
- `successor_guard_excludes_wrap` proves that a guard-admitted step returns
  `last + 1`.

So the shipped composite is fail-closed. The predicate taken alone still is
not. Re-stating it would edit a frozen predicate and is the owner's call.
The witness at the boundary now exists (`SatisfiesING22NextInode u64Max 0`):
it shows what the predicate approves, not that this is right.

## (b) `SatisfiesING11StreamCap`'s `cap = 0` boundary — closed

The only witness was `255 256`. `SatisfiesING11StreamCap 0 0 false` was added
to `native_gateway_kernel_nonvacuous` with 19a.

## (c) I-NG22's persisted counter and orphan handling — open, unbuilt

`specs/invariants.md` I-NG22 requires:
- a per-namespace monotonic counter persisted in the composition store's
  `meta` keyspace;
- `Unauthenticated{inode_orphaned}` for a handle whose inode no longer names a
  live composition;
- the metric `kiseki_native_handle_orphaned_inode_total{tenant}`.

None exists. The counter 19a guards is the FUSE client's local inode table
(`kiseki-client/src/fuse_fs.rs`), which is not persisted and is not
per-namespace. The overflow fix is the small half. It does not build this one.

**Review note (2026-12-20, #458 F1):** the FUSE counter also restarts at
inode 2 on every mount, so its inode numbers repeat across remounts. The
guard prevents wrap within one mount only. The map row's verdict is
therefore UNBUILT, with the kernels counted as having an off-spec caller.
