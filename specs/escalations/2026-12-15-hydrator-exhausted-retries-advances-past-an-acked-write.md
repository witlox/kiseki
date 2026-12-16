# ADR-040's `exhausted_retries` promotion advances past an acknowledged write

**Status** (2026-12-15): **open**. The spec is amended (I-CP6, `theorem.md`
§7 G35c). ADR-040 and the build are not.

**Date:** 2026-12-15
**From:** Phase 23b of the theorem mechanization (bridge review of
`HydratorCompactionGap`)
**To:** architect (ADR-040), implementer
**Severity:** safety. It contradicts the Confirmed invariants `I-CS1` (no
data loss) and `I-X3`, and clause (T) of `specs/theorem.md`.

## The conflict

ADR-040, in the section on transient skips (`040-persistent-metadata-stores.md:361`
and `:761`), says that after `KISEKI_HYDRATOR_TRANSIENT_RETRIES`
consecutive transient skips the hydrator should "advance past the delta
(refusing forever blocks worse failure modes than losing one record)".
I-CP6 used to copy this.

A transient skip is a delta whose apply fails only because something it
depends on has not arrived yet. ADR-040's own common case is "namespace
not yet replicated to this node". Such a delta is not structurally
un-applyable, so D1 does not make it the identity. Advancing past it
leaves the composition store differing from `κ_b` as soon as the
dependency arrives. That is (T)'s refinement line.

Once the log is pruned past the delta, the acknowledged write is in no
store at all. That is loss of an acked write, which I-CS1 forbids
without exception.

The bridge `verification/theorem/BridgeHydratorCompactionGap.lean`
proves the core fact as `advance_without_apply_breaks_refinement`: for a
live delta, advancing without applying is inconsistent with `κ`.

## Decision taken (spec layer)

Under layer precedence, specs are ground truth and ADRs are a view of them,
so ADR-040 is the layer that is wrong. I-CP6 is amended. After the retry
budget is spent the hydrator alarms and keeps retrying, and it does **not**
advance. That costs a stall where ADR-040 accepted a loss. Safety holds
always, progress only after GST: a dependency that arrives after GST
clears the stall.

## Owed

- **Architect:** amend ADR-040's transient-skip section to match I-CP6.
  The ADR's concern is real and must be answered: a dependency that never
  arrives stalls the shard's hydrator forever. That needs an explicit,
  audited operator action (a skip that is itself a logged decision). It
  must not be a silent timeout.
- **Implementer:** check what the hydrator does on `exhausted_retries`.
  This escalation did not read `crates/`; the ADR text implies the build
  advances.
- **Analyst:** decide whether a dependency that can never be met (a
  namespace that was never created) should become D1's identity case, so
  that the operator action above has a definition in the model.

## Implementer step (2026-12-16)

Checked: the build advanced. Past `KISEKI_HYDRATOR_TRANSIENT_RETRIES`
the hydrator promoted the skip to permanent (`reason="exhausted_retries"`)
and moved `last_applied_seq` past the delta, as ADR-040 says.

Fixed to I-CP6 as amended: past the budget the hydrator sets
`kiseki_composition_hydrator_stalled = 1`, logs one error at the crossing,
keeps the durable stuck state counting, and does not advance. When the
delta applies the stuck state and the alarm clear. Test
`hydrator_transient_skip_does_not_advance_until_threshold` was rewritten to
the amended rule first and failed against the old code (it asserted the
promotion before).

Prompted by GH #332 phase 4: with sealed delta payloads, a tenant KEK the
node cannot fetch is a transient skip, so the old promotion would have
turned a keyserver outage into lost acknowledged writes on followers.

Still owed: the architect's ADR-040 amendment, including the audited
operator action for a dependency that never arrives; the analyst's D1
question. The `exhausted_retries` skip label is no longer emitted.


## Architect step (2026-12-16, GH #368)

ADR-040 rev 5 amends §D5.1 and its I-CP6 restatement to the spec: past the
retry budget the hydrator alarms and keeps retrying, and does not advance.
The metric table no longer lists `exhausted_retries`, and the unused
`skip_reason::EXHAUSTED_RETRIES` constant is removed from
`kiseki-composition/src/metrics.rs`, so the label cannot come back.

Still owed, and the reason this file stays open:
- **Architect:** the explicit, audited operator action that clears a
  dependency which can never arrive. Rev 5 states that it must exist and
  must not be a timeout; it does not design it.
- **Analyst:** whether such a delta becomes D1's identity case.
