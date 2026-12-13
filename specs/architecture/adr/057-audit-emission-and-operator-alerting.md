# ADR-057: Audit emission at the enforcement points, and an operator alerting seam

**Status**: Proposed.
**Date**: 2026-12-13.
**Deciders**: Architect. Adversarial review required before implementation.
**Context**: ADR-021 (telemetry + audit), ADR-038 §D4.2 (security posture
events), ADR-052 (audit log as delta-GC consumer), I-A1..I-A6 (audit
invariants), I-K5 (key lifecycle recording). Raised by
`specs/escalations/audit-emission-gap.md` and decided 2026-12-13.

**Numbering note**: 054, 055 and 056 are reserved by
`specs/implementation/enforcement-parity.md` for fragment migration during
drain, the key-epoch retention window, and the binding-agnostic
attestation seam. None is written yet. This ADR takes 057 rather than
collide with those reservations.

---

## Problem

`kiseki-audit` is a complete audit *log*. It has an append-only store with
a Raft-backed and a persistent variant, an `AuditOps` trait
(`append`/`query`/`tip`), a health report, a verified
`audit_policy_kernel`, and **18** `AuditEventType` variants. What it does
not have is callers.

Measured by exhaustive search of `crates/*/src/`, excluding
`#[cfg(test)]` regions and the two test-only crates. Both earlier
inventories of this were incomplete, in opposite directions, so the list
below supersedes the one in
`specs/escalations/audit-emission-gap.md` §1:

| Crate | Site | Event |
|---|---|---|
| `kiseki-keymanager` | `store.rs:76` → `:214`, behind an optional `OnceLock` sink set via `set_audit_log` at `:66` | `KeyRotation` only |
| `kiseki-server` | `runtime.rs:2809` | boot-time posture |
| `kiseki-server` | `web/admin_extra.rs:2679` | admin action |
| `kiseki-server` | `web/admin_extra.rs:3176`, via `kiseki_audit::event::crypto_shred_force_override_event` | shred force-override, **with tenant attribution** |
| `kiseki-server` | `metrics.rs:826` | — (absent from the escalation's list) |

`kiseki-audit`'s own `raft_store.rs:159` and `raft/state_machine.rs:133`
also construct events, but those are the store replicating what it was
given, not an enforcement point emitting.

**Five emission sites for eighteen event types.**

Note `crypto_shred_force_override_event` (`event.rs:154`): it takes
`tenant_id: OrgId` and is live in production. The tenant-attribution
pattern this ADR applies to `KeyRotation` in §4 already exists and
already ships — it simply was not applied to the one event type that
ships everywhere else.

There is no alerting subsystem at all — no `Notifier`, no `AlertSink`, no
webhook, no delivery path of any kind. Two invariants and two BDD
scenarios nonetheless require an operator to *be alerted*, which is a
different capability from an event being recorded: an audit entry is
pulled, an alert is pushed.

### How this was found, and why it matters more than the count suggests

Eight BDD scenarios asserted these claims and passed. They passed because
the `Then` steps appended the event they then asserted was present
(`specs/escalations/audit-emission-gap.md`; fixed in #305, `af889bf`). The
suite was not merely failing to test emission — it was manufacturing the
evidence. A hard-zero gate now forbids the shape
(`verification/self-witnessing-steps.py`, "BDD Then Steps Do Not Write
What They Assert").

The same pattern survives in unit tests, where that gate does not look.
`crates/kiseki-server/src/integrity.rs:302-334` holds two tests whose
comments say *"In production, this triggers an alert"*:

- `core_dumps_blocked_status_variant` asserts `should_alert`, where
  `should_alert = (status == IntegrityStatus::CoreDumpsEnabled)` and
  `status` was assigned that value two lines earlier. A tautology.
- `dev_mode_integrity_monitor_disabled` hardcodes `dev_mode = true`, so
  its `if !dev_mode` guard never fires, the match always yields `false`,
  and the result is discarded into `_alert`. The test cannot fail.

So the alerting subsystem was specified in test comments and never built,
and the tests that referred to it were written so as not to notice. This
is the audit gap's root in miniature.

### The control plane cannot reach the audit log, and this is enforced

The sharpest finding, and the one that sets this ADR's shape.

`crates/kiseki-control/Cargo.toml` depends on exactly three workspace
crates: `kiseki-common`, `kiseki-proto`, `kiseki-tracing`. It does not
depend on `kiseki-audit`, and it **may not** — `make arch-check`
(`Makefile:242`) fails the build on any dep entry matching
`kiseki-(log|chunk|composition|view|gateway|client|keymanager|crypto|raft|transport|server|audit|advisory)`
in that manifest. `audit` is in the list. The isolation is deliberate and
gated.

So the control plane grew its own audit vocabulary, in parallel, which
never reaches the audit log:

| Type | Where | Produced by | Consumed by |
|---|---|---|---|
| `MaintenanceAuditEvent` | `maintenance.rs:44` | `enter_maintenance` (`:62`) | **nothing in production** — the only caller of `enter_maintenance`/`exit_maintenance` anywhere in the repo is `crates/kiseki-log/tests/log_scenarios.rs:162` |
| `NodeAuditEvent` | `node_lifecycle.rs:99` | lifecycle transitions | **only `kiseki-acceptance`** — `steps/operational.rs`, `steps/drain_raft.rs` |
| `AdvisoryAuditEvent` | `advisory_policy.rs:230` | — | nothing outside its own file |
| `TuningAuditEvent` | `storage_admin.rs:705` | — | `#[cfg(test)]`-only by construction |

The BDD suite reads `NodeAuditEvent`s out of control-plane functions that
no production path calls, and treats that as the audit trail. It is the
same defect as the fabricating `Then` steps, one layer further out: the
events are real values produced by real code, and no shipped path
produces them.

**The descriptor-returning design is correct and should be kept.**
`enter_maintenance` returning `(shards, MaintenanceAuditEvent)` is exactly
the right shape for a crate that must not depend on the audit log — it is
the same resolution `arch-check`'s own comment records for the Phase 18e
I-L15 predicate, which was moved to `kiseki-common` because "both may
depend on" it. What is missing is not the descriptor but **the consumer**:
nothing in `kiseki-server` maps these descriptors into
`kiseki_audit::AuditEvent` and appends them.

## Decision

Build both halves. Emission at the enforcement points, and a push seam
for the two alert audiences. Do not widen `AuditEventType` further than
the parked claims require.

### 1. The eight parked claims, and what each needs

| Claim | Event | Emission point | New variant? |
|---|---|---|---|
| device force-init over an existing superblock | `AdminAction` | storage admin path | no |
| admin-triggered chunk repair | `AdminAction` | chunk repair entry | no |
| blocked federation replication (data residency) | `ReplicationBlocked` | `kiseki-control` federation gate → **descriptor**, recorded by the `kiseki-server` consumer of §2b | **yes** |
| tenant configures a Vault provider | `PolicyChange` | external-KMS config path | no |
| internal-provider crypto-shred | `KeyDestruction` | shred path | no |
| shard split | `ShardSplit` | split apply hook | **yes** |
| cluster admin alerted: advisory runtime down | — | alert seam, cluster audience | — |
| tenant admin alerted: tenant KMS unreachable | — | alert seam, tenant audience | — |

Two new `AuditEventType` variants, not fifteen. `ReplicationBlocked`
rather than reusing `PolicyChange`, because residency denial is policy
*enforcement*, not policy *mutation*, and conflating them makes a tenant's
denied-replication history unqueryable.

### 2. Emission is a side effect of the enforcement point, never a separate call

Each emission goes in the function that makes the decision, inside the
same `Result` arm, so a refusal cannot be recorded as an acceptance and a
path cannot be added later that enforces without recording. An emission
helper taking the decision outcome as an argument is **rejected**: it
permits exactly the drift this ADR exists to close.

### 2b. The control plane emits descriptors; one consumer records them

Because `arch-check` forbids `kiseki-control → kiseki-audit`, control-plane
enforcement points return an audit descriptor as part of their result, as
`enter_maintenance` already does. A single consumer in `kiseki-server` —
which depends on both crates — maps every descriptor to a
`kiseki_audit::AuditEvent` and appends it.

Three constraints on that consumer, each closing a defect found above:

1. **The descriptor is part of the result type, not a side channel.** A
   caller cannot obtain the outcome without obtaining the descriptor, so
   it cannot enforce without having something to record. `_ = descriptor`
   is the failure mode, and `#[must_use]` on the descriptor types makes
   discarding it a warning, which `RUSTFLAGS: -Dwarnings` turns into a
   build failure in CI.
2. **One consumer, not one per call site.** The mapping from descriptor to
   `AuditEventType` lives in exactly one module so a new descriptor
   variant fails to compile until it is given a mapping.
3. **The operations themselves must have production callers.**
   `enter_maintenance` has none today. Wiring its descriptor into the
   audit log while nothing calls it would produce precisely the depth-2
   sham the enforcement-parity programme exists to prevent: a recorded
   event on a path that never runs. Each of the six emission claims needs
   its enforcement point confirmed live before its descriptor is wired,
   and `enter_maintenance` is known not to be.

### 3. The audit sink must not be optional

`kiseki-keymanager`'s `OnceLock` sink (`store.rs:66`) means an unset sink
silently drops every event. The emitter is constructed with its sink, and
the constructor is the only way to build it. A deployment with no audit
log configured fails to start rather than running unaudited — consistent
with decision 6 of the enforcement-parity plan (fail closed on audit).

### 4. `KeyRotation` gains tenant attribution

`KeyRotation` is currently one cluster-scoped event with no tenant field,
so per-tenant audit export cannot filter it and
`include_in_tenant_export` (wired in Phase 18d,
`admin_extra.rs`) has nothing to act on for the only event type that
ships today. Add the tenant attribution at the keymanager emission site.
Rotation of the *system* KEK remains cluster-scoped and is recorded with
no tenant; rotation of a *tenant* KEK carries that tenant.

### 5. The alerting seam

A trait with one method, in `kiseki-common` so both control plane and
gateway may depend on it without violating ADR-027's dependency
direction:

```rust
pub trait AlertSink: Send + Sync {
    fn raise(&self, alert: Alert);
}
```

`Alert` carries a severity, an `AlertAudience` (`Cluster` or
`Tenant(OrgId)`), a stable machine-readable `kind`, and a human summary.
Two audiences, because the two parked claims have genuinely different
recipients and a single "operator" audience would leak a tenant's KMS
failure to the cluster log or bury a cluster outage in a tenant's feed.

**Delivery is out of scope.** This ADR specifies the seam and one
in-process implementation that records to the audit log and increments
`kiseki_alert_raised_total{audience,kind}`. Webhooks, email and
Alertmanager integration are a later ADR. The seam is what makes the two
parked scenarios testable; the transport is what makes them useful in
production, and conflating the two is how this subsystem failed to get
built the first time.

**Every alert also emits an audit event.** An alert is a push notification
*about* something that is independently recorded. If the alert transport
is down, the record survives.

## Alternatives considered

**Mark the fifteen unemitted variants DOCUMENTED and build nothing.**
Cheapest and fully honest; rejected at the 2026-12-13 decision point
because it leaves eight specified invariants permanently unenforced and
`AuditEventType` advertising capability it does not have.

**Emit only, and drop the two alerting claims.** Rejected: it is the
larger half of the honesty problem but not the harder half, and the two
alerting scenarios are exactly the ones an operator relies on during an
outage.

**Reuse `PolicyChange` for residency denial.** Rejected; see §1.

**A general-purpose observer/event-bus** that subsystems publish to and
audit subscribes to. Rejected: it decouples the emission from the
decision, which reintroduces the ability to enforce without recording,
and that is the defect being fixed.

## Consequences

- Five emission sites become eleven.
- Two new `AuditEventType` variants take the enum from 18 to 20, so every
  exhaustive `match` over it needs an arm. Intentional: the compiler
  enumerates the callers.
- Variants still unemitted after this ADR must be marked DOCUMENTED in
  `specs/invariants.md` with the reason. The enum must stop advertising
  capability the system does not have; that is half of what made the
  original gap invisible.
- `kiseki-server` gains one descriptor-to-`AuditEvent` consumer module,
  and the four `kiseki-control` descriptor types gain `#[must_use]`.
  `kiseki-control` takes no new dependency, so `arch-check` stays green —
  confirm this is still true in CI rather than by inspection.
- **`enter_maintenance` has no production caller.** Wiring its descriptor
  is blocked on the maintenance-mode operation itself being reachable.
  This is a prerequisite discovered by this ADR, not scoped by it, and it
  may belong with the Phase 20 lifecycle work (plan decision 4 moves
  lifecycle state into control-plane Raft).
- A deployment with no audit sink configured now fails to start. This is a
  breaking operational change and needs a release note.
- The eight parked scenario lines are restored and must then assert via
  `assert_audit_event_emitted` (`tests/steps/helpers.rs`), which queries
  and does not write, so the `self-witnessing-steps` gate keeps them
  honest.
- `integrity.rs`'s two tautological tests are rewritten against the real
  `AlertSink` or deleted. They are the only tests referring to alerting
  and they currently cannot fail.
- Audit volume rises. `AdminAction` and `ShardSplit` are low-rate;
  `ReplicationBlocked` is bounded by denied replication attempts and is a
  plausible flood under a misconfigured federation. Needs a rate
  consideration before implementation, not after.

## Open questions

1. Does `ShardSplit` belong to the audit log or only to the delta log that
   ADR-052 makes audit a consumer of? Splits are already Raft-replicated;
   an audit copy is a second record of the same fact.
2. Should `ReplicationBlocked` be sampled or aggregated under flood, and
   if aggregated, does an aggregated audit event still satisfy I-A2's
   per-event requirement?
3. Does the fail-to-start rule in §3 apply to single-node and development
   deployments, or does it need a `KISEKI_ALLOW_UNAUDITED=1` escape hatch?
   An escape hatch is how `KISEKI_ALLOW_MISSING_KERNEL_REPLAY` stayed
   honest — it is read only as `"1"` and CI pins it to `"0"`.
4. `AlertSink` in `kiseki-common` needs confirming against `arch-check`'s
   dependency rules before implementation.

## Spec references

- `specs/invariants.md` — I-A1..I-A6, I-K5.
- `specs/escalations/audit-emission-gap.md` — the eight parked claims and
  the reachability measurement.
- `specs/escalations/2026-12-13-proof-gates-do-not-gate.md` — why the
  gate that now forbids self-witnessing steps could not, until #309, block
  a merge.
- `specs/architecture/adr/052-audit-log-as-delta-gc-consumer.md` — audit
  as a delta-log consumer; this ADR supplies the events it consumes.
- `verification/self-witnessing-steps.py` — the gate that keeps the
  restored scenarios honest.
