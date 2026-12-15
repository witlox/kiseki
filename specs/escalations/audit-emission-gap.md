# Audit emission: the claims the suite made and the subsystem it lacks

**Status** (triaged 2026-12-15 against `specs/theorem.md`, from this file's own text; not re-verified against code): **superseded** — its §1 inventory by ADR-057 (Accepted), its residual enforcement by `2026-12-13-adr-057-enforcement-points-verified.md`. Kept as the record of the manufactured-evidence steps. Clause: (A).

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

> **SUPERSEDED 2026-12-13 by
> [ADR-057](../architecture/adr/057-audit-emission-and-operator-alerting.md)
> §Problem.** The inventory below was incomplete. It missed
> `kiseki-server/src/metrics.rs:826`, so there are **five** emission sites,
> not four. ADR-057 also records two defects in the events that *do* ship,
> neither visible from this table: `AuditOps::append` never stamps
> `timestamp`, so every `KeyRotation` and every shred force-override is
> persisted at epoch zero; and `append` shards on `tenant_id`, so the
> keymanager's hardcoded `None` routes all key rotations into the System
> shard, making `tenant_export` — the I-A2 implementation — return none of
> them for any tenant. Read ADR-057's table instead of this one. Kept here
> rather than rewritten, because the point of this file is the record of
> what was believed when the scenarios were parked.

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

---

## Addendum, same day: the measurement was wrong, and a gate now exists

Two corrections to §3 above, both found by writing the gate that §Asks did
not ask for.

### The reachability pass missed a live site

The script behind §3's table matched step attributes with a pattern that
required the attribute to sit on one line. `pnfs.rs::then_audit_emitted`
is written across three:

```rust
#[then(
    regex = r#"^a `SecurityDowngradeEnabled\{reason="plaintext_nfs"\}` audit event is emitted$"#
)]
```

So it was never considered, and it is bound — `pnfs-rfc8435.feature:97`.
There were **nine** live sites, not eight. The table above lists the eight
that were parked; this is the ninth, and it is the most interesting of them
because it is **half honest**:

```rust
let s = res.as_ref().expect("expected Ok");
assert_eq!(s.audit_event, Some(AuditEventType::SecurityDowngradeEnabled));  // real
...
world.pnfs.audit_log.append(AuditEvent { ... });                            // fabricated
assert!(!world.pnfs.audit_log.query(&q).is_empty());                        // tautology
```

The first assertion reads the production security gate's own decision and is
worth keeping — sabotaging `nfs_security.rs:102` to `audit_event: None` makes
the scenario fail, which is the proof that it discriminates. The append's
comment said it was there "so downstream Thens can also assert presence", but
no other step reads that log: the only reader was the assertion three lines
below it. Both the append and the tautology are gone; the real assertion
stands alone and the scenario still passes, so **no claim was parked for this
one**.

The lesson is the same one the third split-midpoint site taught, in a
different medium: a hand-rolled pattern that finds most instances reads as
having found all of them. §3's numbers were produced by exactly the kind of
measurement this programme exists to distrust.

### The defect class is now gated

`verification/self-witnessing-steps.py`, in `make verify` and as its own CI
job. It reports two shapes over every `Then` body:

- **self-witness** — a path is written and that same path appears inside an
  `assert!` in the same body.
- **write-only** — the body writes world state and contains no assertion at
  all, so it is a write wearing a `Then`'s name.

It is a **hard zero**, not a ratchet: unlike unbound-steps there is no
backlog, because a step of either shape is never the right way to express an
assertion. The eight remaining unbound instances (`control.rs` ×6,
`kms.rs::then_tamper_audit`, `operational.rs::then_op_alert_raised`) were
converted to loud failures to reach it, which cost nothing — they were
already unreachable, so the unbound ceiling did not move.

Two deliberate non-findings, to keep the gate honest:

- `log.rs::then_new_shard` writes `w.shard_names` and asserts the shard
  exists. The write is bookkeeping for a later step, not evidence for its own
  assertion, and it is not reported.
- The parser is paren-matched rather than regexed when extracting an
  assertion's arguments. A regex to the first `);` runs past a multi-line
  `assert_eq!` and swallows the statements after it, which manufactures false
  positives — the first draft of this gate did exactly that and flagged the
  pNFS step for the wrong reason.

Four separate steps in this sweep asserted a property their own setup
guaranteed: `leader.is_some()` against an unconditional `Some(node_id)`,
`!audit_events.is_empty()` after pushing to it, and the two above. That is
the shape worth gating, and it now is.
