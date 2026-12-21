# A shard split recorded at request time conflicts with ADR-057 R1

**Status**: Resolved 2026-12-21 by owner decision: R1 rev 4 is route (a) for every topology change. A topology change commits a `requested` record before it is proposed and its outcome after. Splits land in PR #492; `CreateNamespace` gets the same wrapper; merge needs it before `MERGE_COPY_AND_RETIRE_WIRED` is set.
**Date**: 2026-12-21
**From**: implementer (enforcement-parity, I-A7)
**To**: owner, then architect
**Clause**: (A), I-A7. Not a rule-8 conflict: no Confirmed invariant
contradicts another. It is an ADR whose choice an implementation departs
from, which the standing rule escalates.

## What was built

PR #492 (`parity/audit-a7-split`) wraps `SplitShard`
(`crates/kiseki-server/src/storage_admin.rs::split_shard`) in the
`audited` helper:
- `SplitShard <shard>: requested` is committed to the audit log before
  `RecordSplit` carries the change;
- the outcome is recorded afterwards;
- a split that the audit log cannot record is refused with UNAVAILABLE.

That is route (a) of `theorem.md` §4 (A).

## What ADR-057 decided

R1, as narrowed by rev 3 (2026-12-15):
- **Original decision:** a split is not copied into the audit log at the
  time. The delta log records it, and a copy carries its own drift risk.
- **Rev 3:** the record is not waived but deferred. It must reach the
  audit log before the split's log entry is pruned or its shard retired.
  That is route (c) while the entry is retained, plus a record written at
  GC time.

`theorem.md` §4 (A) cites R1 as the source of route (c).

## Why this is an ADR conflict and not a spec conflict

- (A) is met by *any* of its four routes. Route (a), a record in `𝒜` at
  once, is always admissible. So #492 satisfies (A) and I-A7: the record
  exists before the entry could be pruned.
- What #492 departs from is R1's *choice* of route (c), made to avoid a
  second record of the same fact.
- #492 also couples split availability to the audit log. A split is
  refused while the audit group cannot commit. R1 did not choose that.

## Why build (a) anyway

Route (c)'s GC-time record needs the audit log to be a GC consumer of
the delta log (I-A4). I-A4 is UNBUILT: `gc_boundary` registers only the
hydrator (`enforcement-map.md`, I-A4 row). Until it exists, a split's
log entry can be pruned with no audit record ever written. That breaks
I-A7 today, on the route the ADR chose.

## Options

1. **Keep (a) (#492), amend R1 (recommended).**
   - Splits are recorded at request time, until route (c)'s GC-time
     record exists.
   - Cost:
     - a second record of each split, which is rare: an admin RPC, and
       no automatic splitting exists (I-L6 UNBUILT);
     - splits are refused while the audit group is unavailable, the same
       coupling as every other admin action under D29a-ii.
   - The ADR is amended, not replaced: R1 rev 4 records (a) as the
     interim route.
2. **Follow R1: hold split recording until I-A4 is built.** Close #492,
   build the I-A4 GC consumer, then record each split before its entry is
   pruned. I-A7's topology class stays unmet until then.
3. **Both.** Merge #492 now, and drop the request-time record once the
   GC-time record exists.

## What is not affected

- #492's I-L15 mutant regeneration and its parity records stand on their
  own.
- `CreateNamespace` map updates and merges are unaffected. Merges are
  refused today.
