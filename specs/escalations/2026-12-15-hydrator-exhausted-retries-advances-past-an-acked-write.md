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
