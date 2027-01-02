# ADR-057: Audit emission at the enforcement points, and an operator alerting seam

**Status**: Accepted (rev 4 — R1 moved to route (a) at request by owner decision 2026-12-21; rev 3 narrowed it 2026-12-15 by `specs/theorem.md` G19; see R1).
**Date**: 2026-12-13. Rev 2 same day — open questions 1–4 decided.
**Deciders**: Architect. Adversarial review required before implementation.
**Context**: ADR-021 (telemetry + audit), ADR-038 §D4.2 (security posture
events), ADR-009 §§29-33 (audit log sharding and GC), I-A1..I-A6 (audit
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
a Raft-backed and a persistent variant, a five-method `AuditOps` trait
(`append`/`query`/`tip`/`total_events`/`tenant_export` — earlier notes in
this programme, including `audit-emission-gap.md`, recorded three), a
health report, a verified
`audit_policy_kernel`, and **18** `AuditEventType` variants. What it does
not have is callers.

Measured by exhaustive search of `crates/*/src/`, excluding
`#[cfg(test)]` regions and the two test-only crates. Both earlier
inventories of this were incomplete, in opposite directions, so the list
below supersedes the one in
`specs/escalations/audit-emission-gap.md` §1:

| Site | `event_type` | `tenant_id` | `timestamp` |
|---|---|---|---|
| `kiseki-keymanager/src/store.rs:76` → `:214`, behind an optional `OnceLock` sink set at `:66` | `KeyRotation` | **`None`, hardcoded at `:85`** | **zeroed** |
| `kiseki-server/src/runtime.rs:2809` | a variable, `audit_type` | `None` | `now_ms` |
| `kiseki-server/src/web/admin_extra.rs:2679` | `AdminAction` | `Some(tenant)` | `now_ms` |
| `kiseki-server/src/web/admin_extra.rs:3176`, via `event.rs:154` `crypto_shred_force_override_event` | `KeyDestruction` | `Some(tenant)` | **zeroed** |
| `kiseki-server/src/metrics.rs:826` | `SecurityDowngradeEnabled` | `None` | `now_ms` |

> **Implementation note (2026-12-19, ist, not a decision).** The
> `admin_extra.rs:3176` row is gone. `POST /admin/keys/shred` destroyed
> no key while it recorded a `KeyDestruction` force-override, so it now
> answers 501 and records nothing (D26a-iii, `enforcement-parity.md`).
> `crypto_shred_force_override_event` has no caller.

`kiseki-audit`'s own `raft_store.rs:159` and `raft/state_machine.rs:133`
also construct events, but those are the store replicating what it was
given, not an enforcement point emitting.

**Five emission sites for eighteen event types.** Four variants are
provably emitted — `KeyRotation`, `AdminAction`, `KeyDestruction`,
`SecurityDowngradeEnabled` — plus whatever `audit_type` takes at
`runtime.rs:2809`. So roughly thirteen of eighteen variants are declared,
documented and never constructed outside tests.

Note `crypto_shred_force_override_event` (`event.rs:154`): it takes
`tenant_id: OrgId` and is live. The tenant-attribution pattern §4 applies
to `KeyRotation` already exists and already ships; it was simply not
applied to the event type emitted everywhere else.

### Two defects in the events that *do* ship

Reading `AuditOps::append`'s concrete implementation
(`store.rs`, `impl AuditOps for AuditLog`) settles both.

**(a) The timestamp is never stamped on append, and two emitters send
zero.** `append` takes `mut event`, overwrites `event.sequence` from the
verified `audit_policy_kernel::next_audit_sequence`, and sets the shard
tip. It does **not** touch `event.timestamp`. So the keymanager's zeroed
`DeltaTimestamp` (`physical_ms: 0`, `millis_since_epoch: 0`,
`node_id: NodeId(0)`) persists, as does
`crypto_shred_force_override_event`'s.

Every `KeyRotation` and every shred force-override in the audit log is
therefore recorded at epoch zero. Those are the two **key-lifecycle**
events — precisely the ones where *when* is the point. A crypto-shred that
cannot be placed in time cannot be shown to have occurred before a
retention deadline, which is the question such a record exists to answer.
The three `kiseki-server` sites stamp `now_ms` correctly, so the pattern
is known and followed in three places out of five. The `SequenceNumber(0)`
in the same constructors *is* a harmless placeholder; the timestamp is
not.

**(b) `tenant_id: None` is not merely unfilterable — it is the wrong
shard.** `append` computes
`event.tenant_id.map_or(ShardKey::System, ShardKey::Tenant)`. With the
keymanager hardcoding `None`, every `KeyRotation` lands in the **System**
shard, so `tenant_export(tenant_id)` — which exists, and is the I-A2
implementation — returns no key rotations for any tenant. The problem §4
fixes is a routing error, not a missing filter.

The keymanager's own doc comment at `store.rs:74-75` justifies the `None`:
*"Tenant scope is left as `None` because system-wide rotations apply to
every tenant."* `rotate()` is also the call the tenant-KEK path uses, so
the comment defends a wrong value with a false premise. Same defect class
as `openraft_store.rs:422`'s docstring in Phase 18e — a comment asserting
a property the code does not have.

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
`crates/kiseki-server/src/integrity.rs` held two tests, removed on
2027-01-02 (ADR-018, amendment), whose comments said *"In production, this
triggers an alert"*:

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
| ~~shard split~~ | — | — | **withdrawn, R1**: splits are already Raft-replicated; no audit copy |
| post-shred decrypt-cache wipe (**R4**) | `KeyDestruction` | shred-signal subscriber → `MemGateway::wipe_decrypt_cache` | no |
| cluster admin alerted: advisory runtime down | — | alert seam, cluster audience | — |
| tenant admin alerted: tenant KMS unreachable | — | alert seam, tenant audience | — |

**One** new `AuditEventType` variant after R1, not two and not fifteen:
`ReplicationBlocked`, rather than reusing `PolicyChange`, because residency
denial is policy *enforcement*, not policy *mutation*, and conflating them
makes a tenant's denied-replication history unqueryable. The enum goes
from 18 to 19.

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

**No schema change is needed.** `AuditEvent` already carries
`tenant_id: Option<OrgId>` (`event.rs:73`). The defect is that
`kiseki-keymanager`'s `audit_event` constructor hardcodes `None`
(`store.rs:85`), which per Problem §(b) routes every `KeyRotation` into
the System shard and makes `tenant_export` return nothing for any
tenant's key rotations. `include_in_tenant_export`, wired in Phase 18d,
has nothing to act on for the only event type that ships.

The fix: thread the tenant through to the emission site and delete the
doc comment at `store.rs:74-75` that justifies the `None`. Rotation of the
*system* KEK stays cluster-scoped and is recorded with no tenant;
rotation of a *tenant* KEK carries that tenant. This is a small change,
not a design — the shipped `crypto_shred_force_override_event` is the
pattern.

**Fix the timestamp in the same change.** Per Problem §(a) the keymanager
and `crypto_shred_force_override_event` both persist an epoch-zero
`DeltaTimestamp`. Leaving that while adding tenant attribution would
produce correctly-attributed events that still cannot be ordered. Two
options, and this ADR picks the second: stamp at each emitter as the three
`kiseki-server` sites already do, or stamp centrally in `append` as it
already does for `sequence`. **Stamp in `append`** — it is one place
instead of eleven, it cannot be forgotten by a new emitter, and it mirrors
the existing `sequence` handling. An emitter-supplied non-zero timestamp
must then be preserved rather than overwritten, so that a replayed or
forwarded event keeps its original time; `append` fills only a zero.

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

**Mark the ~13 unemitted variants DOCUMENTED and build nothing.**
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

- Five emission sites become eleven (seven emission claims after R1's withdrawal, plus R4's shred-signal wipe, plus the two alert audiences).
- One new `AuditEventType` variant (`ReplicationBlocked`) takes the enum
  from 18 to 19 after R1, so every exhaustive `match` over it needs an
  arm. Intentional: the compiler enumerates the callers.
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
- `append` gains timestamp stamping for zero-valued timestamps, which
  changes the recorded time of `KeyRotation` and shred force-override
  events from epoch zero to the real time. Existing persisted events keep
  their zeros; a migration note is needed, and any retention or export
  logic that reads those timestamps must tolerate both.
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

## Resolutions (rev 2)

All four open questions were decided 2026-12-13. Recorded with the
mechanism each decision implies, because three of the four were answered
with a question mark — the answer was the direction, and the detail below
is mine.

### R1 — `ShardSplit` does **not** go in the audit log

Decided: no. Splits are already Raft-replicated through the delta log, and
an audit copy is a second record of the same fact with its own drift risk.

> **Rev 3 (2026-12-15) — narrowed, not reversed.** The delta log is a
> record only while the entry is retained: logs are pruned (`I-L4`) and
> shards retired (ADR-034). `I-A4` (Confirmed) makes the audit log a GC
> consumer, so before a split's log entry is pruned or its shard retired,
> the audit log must capture it. R1 therefore defers the audit record to
> that point instead of waiving it, and the consequence below — "only one
> new variant" — no longer holds: a topology variant is needed at GC time.
> `specs/theorem.md` §4 (A), route (c), and §7 G19.
>
> **Rev 4 (owner decision, 2026-12-21): every topology change is recorded
> by route (a), at request.** This covers split, merge and map updates
> (`CreateNamespace` included). They are recorded the way storage-admin
> actions are, as an `AdminAction` audit record written synchronously
> with the request. This supersedes rev 3's deferral to GC time, and
> I-A4 is no longer needed for topology history.
> - Records are automatic, with no operator work, and topology changes
>   are rare against D32b's rate.
> - The rows "shard split … withdrawn, R1" in §1 and the consequence
>   below describe rev 2 and are kept as history.
> - `specs/theorem.md`'s E_sec table carries the current route.
> - The decision is recorded in `specs/implementation/enforcement-parity.md`
>   ("Owner decision, 2026-12-21: R1 rev 4").

Consequence: **only one new `AuditEventType` variant**,
`ReplicationBlocked`. The enum goes from 18 to 19, not 20. §1's shard-split
row is withdrawn.

`specs/features/log.feature`'s parked claim — *"a `ShardSplit` event is
emitted"* — is therefore **not restorable**. It must be marked DOCUMENTED
against this decision, or rewritten to assert the delta-log record that
does exist. Seven of the eight parked claims remain in scope; this one is
closed by deciding the behaviour away, which is a legitimate outcome and
must be recorded as such rather than left looking unbuilt.

### R2 — `ReplicationBlocked` is sampled, and I-A2 permits it

Decided: sample.

**The I-A2 objection in the original open question was wrong, and it was
my error.** That question asserted "I-A2's per-event requirement". I-A2
(`specs/invariants.md:123`) says no such thing. Verbatim: *"Tenant audit
export: filtered to tenant's events + relevant system events. Delivered on
tenant VLAN. **Coherent enough for independent compliance demonstration**."*
The bar is coherence for compliance, not one row per occurrence. Sampling
was never prohibited; I invented the prohibition while citing the
invariant.

Mechanism: emit per-event up to a per-tenant-per-window threshold, then
switch to a windowed aggregate record carrying the suppressed count, so
the export never loses either the **fact** of denial or its **magnitude**.
That is more coherent for a compliance reader than ten thousand identical
rows, not less. *Amended 2026-12-15 (`theorem.md` G40b, G40e):* the
aggregate is owed within the configured window `δ_A`. A window still open
when its writer crashes is answered on recovery by a gap record naming
the class, tenant and interval. A tenant in backpressure mode gets no gap,
so its windows must survive a crash, or its denials are recorded per
event. Also emit
`kiseki_replication_blocked_total{tenant,reason}` so the magnitude is
available without reading the audit log at all.

### R3 — the unaudited hatch exists for development and is **unreachable in production**

Decided: a hatch, but never available in production.

A runtime env var cannot deliver that. The repo's existing convention —
`KISEKI_ENABLE_TEST_KNOBS=1`, read at request time
(`kiseki-server/src/web/api.rs:922`) — is settable by anyone on any
deployment, so it would make "never in prod" a policy rather than a
property.

Mechanism: a **compile-time cargo feature**, off by default. The env var
is consulted only inside `#[cfg(feature = "unaudited-dev")]`; without the
feature the code does not exist, so no environment can enable it.

This is enforceable here because release binaries are built with explicit
feature lists and never `--all-features`:
`.github/workflows/release.yml:63` (`cargo build --locked --release -p
kiseki-server`) and `:169-170` (explicit `kms-*` features only). The
precedent is `[features] default = []` in
`crates/kiseki-server/Cargo.toml:15` with `pprof` and `dhat` as opt-ins.

Required alongside: a check asserting `unaudited-dev` appears in no
release build command and in no default feature set. Without it the
property decays to a convention the first time someone adds
`--all-features` to a release job.

### R4 — the decrypt-cache shred gap is wired per this ADR

Decided: wire it, not accept the exposure window.

`crates/kiseki-gateway/src/mem_gateway.rs`'s `wipe_decrypt_cache` has no
callers, so plaintext chunk bytes outlive a crypto-shred of their tenant
key by up to one `read_decrypt_cache_ttl`
(`specs/escalations/2026-12-13-comments-that-claim-wiring-that-does-not-exist.md`
§1). It becomes a **ninth** item in §1: the shred-signal subscriber that
§1 and §5 specify must call it, and the wipe emits `KeyDestruction` with
the entry count — which is what that function's doc already claimed and
what made the gap invisible.

### R5 — `AlertSink` in `kiseki-common` (answered in rev 1)

Permitted. `kiseki-common` is absent from the forbidden-dependency pattern
at `Makefile:242`, and `arch-check`'s own comment names it as the correct
home for a rule two layers must share, citing the Phase 18e I-L15
predicate as precedent.

### Still to verify before any descriptor is wired

§2b.3 requires each emission claim's enforcement point be confirmed live
first. Only `enter_maintenance` has been checked, and it is **not** live.
The remaining five are unverified and that verification is the first
implementation task, not an assumption to build on.

## Spec references

- `specs/invariants.md` — I-A1..I-A6, I-K5.
- `specs/escalations/audit-emission-gap.md` — the eight parked claims and
  the reachability measurement.
- `specs/escalations/2026-12-13-proof-gates-do-not-gate.md` — why the
  gate that now forbids self-witnessing steps could not, until #309, block
  a merge.
- `specs/architecture/adr/009-audit-log-sharding.md` §§29-33 + Amendment
  (2026-12-13) — audit as a delta-GC consumer; this ADR supplies the
  events it consumes. (Previously cited ADR-052, which restated ADR-009
  and was deleted.)
- `verification/self-witnessing-steps.py` — the gate that keeps the
  restored scenarios honest.
