# Audit emission: the claims the suite made and the subsystem it lacks

**Date**: 2026-12-12
**From**: implementer (enforcement-parity, BDD-honesty tranche 2)
**To**: architect
**Severity**: Medium. No production defect. The defect is in the tests —
they manufactured the evidence they then checked.

This is the file `specs/fidelity/INDEX.md:269` has instructed an
implementer to write since that sweep; action item §5(c). It did not exist
until now, which is itself the pattern: a prescribed escalation that
nobody filed, sitting next to a prescribed fix that nobody applied.

---

## 1. What production actually emits

Exhaustively, across `crates/*/src/`:

| Crate | Emits |
|---|---|
| `kiseki-keymanager` | `AuditEventType::KeyRotation`, and only that — `store.rs:214`, behind an optional `OnceLock` sink |
| `kiseki-server` | three sites: `runtime.rs:2809`, `web/admin_extra.rs:2679`, `web/admin_extra.rs:3176` |

Nothing else emits anywhere. And there is **no alerting or notification
subsystem at all**: no `notify_*`, no `alert_*`, no `Notifier`, no
`AlertSink` in any production crate.

So every scenario claiming "the cluster admin is alerted", "the tenant
admin is notified", or an audit event of any type other than
`KeyRotation`, was claiming behaviour that does not exist.

## 2. What the steps were doing instead

**31 step definitions write to an audit log inside their own body.** The
purest form, `kms.rs::then_shred_audit`:

```rust
w.control.audit_events.push("crypto_shred".into());
assert!(!w.control.audit_events.is_empty());
```

Push a string, assert the vector is non-empty. It cannot fail. Two of them
(`log.rs::then_split_event`, `log.rs::then_audit_logged`) do not even
assert — they append and return, so the step is a write with a `Then`'s
name on it.

Several comments state the fabrication as though it were the system:

- `gateway.rs::then_tenant_admin_alerted` — *"append to the audit log **so
  the tenant admin is alerted via the standard pipeline**"*. The test is
  the pipeline.
- `operational.rs::then_alert_tenant_admins` — *"Verify that per-tenant
  audit events **can be appended**"*. That verifies the audit library
  accepts appends, which is `kiseki-audit`'s own unit-test concern, not a
  property of the system under test.
- `control.rs::then_blocked_replication_audited` — pushes the literal
  string `"audit-event"`.

**A further 19 step definitions have empty bodies** under a
`// TODO: wire audit infrastructure` comment — a `Then` named "the access
attempt is recorded in the audit log" that asserts nothing. Less harmful
than fabrication (it claims nothing rather than claiming falsely) but it
still reads as coverage in the step inventory.

## 3. How much of it was live

This is the part that changes the priority, and it is why the INDEX's
"30+ sites" overstated the urgency:

| Population | Total | Reachable from a scenario |
|---|---|---|
| Step defs that write to an audit log in their own body | 31 | **7** |
| Empty-body `TODO: wire audit` step defs (plain-string) | 19 | **7** |

So 36 of the 50 are unreachable — part of the 1 867 unreachable step
definitions already recorded in
`specs/implementation/enforcement-parity.md`. They cost nothing at runtime
and mislead only a reader of the step sources.

The 7 live fabricating steps bound exactly 8 scenario lines:

| Feature | Scenario | Parked claim |
|---|---|---|
| `block-storage.feature:37` | Force-initialize over existing superblock | the operation is recorded in the audit log |
| `chunk-storage.feature:55` | Admin-triggered chunk repair | the operation is recorded in the audit log |
| `control-plane.feature:38` | Data residency enforcement in federation | the blocked replication attempt is recorded in the audit log |
| `external-kms.feature:15` | Tenant configures Vault provider | the configuration event is recorded in the audit log |
| `external-kms.feature:134` | Internal provider crypto-shred | the shred event is recorded in the audit log |
| `log.feature:87` | Shard split triggered by hard ceiling (I-L6) | a ShardSplit event is emitted |
| `operational.feature:152` | Advisory subsystem outage F-ADV-1 | cluster admin is alerted to restart the advisory runtime |
| `protocol-gateway.feature:187` | Gateway cannot reach tenant KMS | the tenant admin is alerted |

## 4. What this tranche did

**Parked the 8 claims rather than deferring 8 scenarios.** Each of those
scenarios also contains steps that genuinely verify something — the
force-init behaviour, the repair trigger, the residency block itself.
Tagging the whole scenario `@deferred-feature` would have discarded that
real coverage to quarantine one unverifiable `And`. So the single claim
line is removed and replaced by a comment above its scenario naming the
gap and pointing here; the rest of the scenario keeps running.

**Converted the 7 step bodies to loud failures** naming what does not
emit, so the claim cannot silently fabricate again if a line is restored
before emission exists.

**Added the helper the INDEX asked for** —
`helpers::assert_audit_event_emitted` — which queries and never writes.
Its doc states why no before/after snapshot is needed: cucumber builds a
fresh `World` per scenario, so the log starts empty and any matching event
necessarily arrived during the scenario.

**Converted one empty body to a real assertion.**
`crypto.rs::then_tenant_rotation_audit` — its `When` drives the same
`key_store.rotate()` that really does emit `KeyRotation`. Honesty note:
that step is itself unbound, so this changes no test outcome; it is a code
correction, not new coverage. The `(tenant export)` half of its name
remains unchecked because `rotate()` emits a single cluster-scoped event
with no tenant attribution — see the asks below.

**Side effect on the gate.** Removing 8 bound step lines makes their step
defs unreachable, so `verification/unbound-steps.py`'s ceiling rises by 8.
That is the gate working as intended: it makes the cost of parking a claim
visible in a number rather than letting it vanish.

---

## Asks

1. **Does the audit subsystem get built, or do these invariants get marked
   DOCUMENTED?** INDEX §5(c) offers both. Eight scenarios' worth of claims
   are now parked on the answer. The cheapest honest outcome is to mark the
   non-`KeyRotation` audit invariants DOCUMENTED and delete the alerting
   claims from the specs entirely, since no ADR proposes an alerting
   subsystem.

2. **`KeyRotation` has no tenant attribution.** `MemKeyStore::rotate`
   emits one cluster-scoped event, so a *tenant* audit export cannot be
   filtered from it. Any invariant about per-tenant audit export of key
   events is unimplementable as the emission stands. This interacts with
   18d's `include_in_tenant_export` wiring.

3. **The remaining 36 unreachable step defs** are dead weight in the same
   population as the 1 867. Recommend they be swept with that cohort
   rather than individually, once the sizing sample in 22c decides
   delete-vs-write-the-scenario.
