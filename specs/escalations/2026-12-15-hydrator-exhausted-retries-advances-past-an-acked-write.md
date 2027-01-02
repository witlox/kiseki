# ADR-040's `exhausted_retries` promotion advances past an acknowledged write

**Status** (2027-01-02): **partly open.** The code follows I-CP6. Left is text only (GH
#368).

**Earlier status** (2026-12-15): **open**. The spec is amended (I-CP6, `theorem.md`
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

## Can a dependency never arrive? (2026-12-16, delegated read, partly re-checked)

The hydrator emits exactly three transient skips (`hydrator.rs`):
`namespace_not_registered` (`stage_create`), `update_before_create`
(`stage_update`) and `tenant_key_unavailable`.

- **A namespace created through the control plane cannot stall a node
  forever.** `L_cp` replay, the boot drain `rehydrate_gateway_namespaces`
  and snapshot install all restore it, so the stall lasts only until
  `L_cp` catches up. ADR-040 §D11's "tenant-created namespaces aren't
  replicated yet" is stale for this path.
- **A namespace created on the fallback path can.** When the control-plane
  provisioner errors, `ensure_namespace_exists` logs "falling back to local
  single-shard registration" and carries on (re-checked:
  `mem_gateway.rs:1861-1873`). It emits one `NamespaceCreate` delta on
  shard 1, and followers keep that namespace only in memory. A follower that
  applies it, advances past it and then restarts never sees it again: the
  hydrator resumes after it, and `L_cp` never had it. The next acked PUT into
  that bucket stalls that follower for good. Both steps are in F (F5
  control-plane outage, F1 crash-recover). This is an implementer defect,
  not a model case. Traced, not reproduced.
  **Closed 2026-12-23** (I-A7 blocker 1): the fallback is gone. A first touch
  the control plane or the audit log cannot take is refused, retryably.
- **A namespace that was never created cannot be acknowledged.**
  `comps.create` fails with `NamespaceNotFound` before the emit and the ack.
  No namespace delete exists.
- **`update_before_create` is unreachable today.** No production code emits
  an `Update` delta.
- **`tenant_key_unavailable` is permanent only through misconfiguration
  (an unconfigured node or a corrupt root, both fixable so that the key
  arrives) or permanent tenant-key loss under F7.** C3 already makes that
  loss equivalent to crypto-shred.
- **The model has no "never arrives".** `TheoremModel.lean`'s `apply` is a
  context-free LWW on the key with no precondition. Every transient skip
  comes from the implementation's `apply` being partial over auxiliary state,
  and refinement (C1) requires that state to be rebuildable from the truth.
  Fallback namespaces are not.

Conclusion: **no new D1 identity case and no operator "skip" for missing
namespaces.** Fix the fallback path, which is filed as GH #371. The operator
action for the one in-F case (tenant key lost for good) is the existing
audited crypto-shred.

Two questions this raised, for the analyst:
- `TenantShredded` is a permanent skip that advances past a delta `κ`
  contains. D1/`α_cs` needs a stated treatment for a shredded tenant's
  deltas (identity, or ⊥ under C2/C3). Without one, the shred skip is the
  same refinement break as G35c.
- `Undecryptable` also advances. A node holding wrong key material for an
  epoch would then skip a live acked delta, which is the advance-without-apply
  that `advance_without_apply_breaks_refinement` forbids. This is inferred,
  not run. **Closed 2026-12-24:** it stalls and alarms (I-CP6 as amended;
  test `an_entry_this_node_cannot_decrypt_stalls_the_hydrator`).
