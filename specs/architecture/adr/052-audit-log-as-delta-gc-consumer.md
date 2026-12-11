# ADR-052: Make the audit log a delta-log consumer so it gates GC (I-A4)

**Status**: Proposed.
**Date**: 2026-12-11.
**Deciders**: Architect. Adversarial review required before implementation.
**Context**: ADR-021 (telemetry + audit), ADR-033/ADR-034 (shard topology,
watermark GC), ADR-040 (persistent metadata stores), I-A1..I-A6 (audit
invariants), I-L4 (GC requires all consumers advanced), I-O6 (compaction).
Raised by the 2026-12-11 boundary audit: escalation finding B3.

---

## Problem

**The audit log is not a floor for delta garbage collection**, so deltas can be
pruned before the audit exporter has captured them — an unrecoverable audit gap.

The proven rules `is_delta_gc_eligible(seq, wm_nfs, wm_s3, wm_audit)`
(`shard_kernel.rs:29`) and `audit_consumer_allows_delta_gc`
(`audit_policy_kernel.rs:46`) both model audit as a watermarked consumer. Both
are orphans.

Production computes the GC boundary as `min()` over *registered* consumers
(`kiseki-log/src/watermark.rs:54` `gc_boundary()`, consumed at
`raft/state_machine.rs:798` and `store.rs:457`). The only consumer registered in
production is `HYDRATOR_CONSUMER` (`raft_shard_store.rs:1467`). `"audit"`
appears as a watermark key **only** in a `#[cfg(test)]` fixture
(`raft_shard_store.rs:2363`).

The underlying reason is architectural, not an omission:

> **`kiseki-audit` never reads the delta log.** `AuditStore::append(event)` is a
> *push* API, called directly by whatever performs an auditable action. There is
> no audit position in the delta log, so there is nothing to register as a
> watermark.

`register_consumer(shard_id, consumer, position)` is already generic and
`"hydrator"` uses it, so registering `"audit"` is mechanically trivial — the
missing piece is a *position*.

**Failure scenario**: the hydrator advances past sequence N; the audit exporter
is behind at N-500; the next applied `AdvanceWatermark` truncates 500 deltas the
audit log never captured. The I-A5 safety-valve marker never fires because
nothing consults it.

## Decision

**Give the audit path a delta-log position, then register it as a consumer.**

Two sub-decisions, and the first is the real choice:

### 1. Where does the audit position come from?

**Chosen: correlate at emit time.** Auditable actions already happen on the
write path, which knows the delta sequence it is committing. `AuditEvent` gains
`delta_seq: Option<SequenceNumber>`, populated when the action corresponds to a
delta. The audit store tracks the highest contiguous `delta_seq` it has durably
persisted, and that becomes the `"audit"` watermark.

Rejected alternative: **make the exporter consume the delta log** (a true
`read_deltas` loop). Architecturally cleaner — audit becomes a genuine
consumer with no coupling to emit sites — but it means reconstructing auditable
events from deltas, duplicating the semantics already known at emit time, and
it cannot audit actions that produce no delta (reads, auth failures,
admin queries). Those are exactly the events compliance cares about.

### 2. Fail-open or fail-closed when audit lags?

**Chosen: fail-closed, with a bounded safety valve.** If the audit watermark
has not advanced, GC stops for that shard. I-A4 is a compliance control; losing
audit coverage to reclaim space is the wrong trade. The safety valve (I-A5)
emits a marker and raises an alert when the audit watermark lags beyond a
threshold, so an audit-store outage degrades to "delta log grows" rather than
"silent audit gap" *or* "cluster wedges".

`min()` over registered consumers already gives fail-closed behaviour for free
once `"audit"` is registered — a missing or stale consumer holds the boundary
down. The work is ensuring an *unregistered* audit consumer cannot be mistaken
for "nothing to wait for", which is today's bug.

## Alternatives considered

**A. Status quo — audit is push-only, GC ignores it.** Rejected: that is the
defect.

**B. Register `"audit"` with a position that is always the shard tip.**
One line, no schema change. Rejected: it makes the audit watermark meaningless
(always satisfied), which is worse than not registering — it looks enforced.

**C. Never prune deltas.** Trivially correct, unbounded growth. Rejected,
though it is the current *de facto* behaviour on any shard whose hydrator
stalls.

**D. Separate audit retention from delta GC entirely** — audit copies what it
needs into its own durable store before GC runs, and GC does not wait.
Genuinely attractive: it decouples the two subsystems and avoids a cross-system
watermark. Rejected for now only because "has audit durably copied it?" is
itself a watermark by another name; worth revisiting if the emit-time
correlation proves fragile.

## Consequences

**Positive.** I-A4 becomes enforced. Two orphaned proofs gain callers. The
audit gap becomes impossible rather than undetected.

**Negative.** `AuditEvent` gains a field — a persisted-format change for the
audit store. Emit sites on the write path must thread the delta sequence
through, which touches many call sites and is easy to miss (a missed site
yields a permanently lagging watermark, hence the safety valve). Fail-closed GC
means an audit-store outage now causes delta-log growth, which needs an
operational runbook entry.

**Neutral.** Alternative B is available as a deliberate interim if the format
change must wait — but it must be labelled UNBUILT in the enforcement map
rather than counted as enforcement.

## Open questions

1. `Option<SequenceNumber>`: how are audit events with no delta (reads, auth
   failures) ordered relative to the watermark? They must not block it.
2. Per-shard audit watermarks, or one global? The delta log is per-shard; the
   audit store may not be.
3. What threshold triggers the I-A5 safety valve, and does it halt writes or
   only alert?
4. Does `audit_consumer_allows_delta_gc` need a new conjunct for "audit
   consumer is registered at all"? Today an unregistered consumer is invisible
   to `min()` — which is the root bug and arguably belongs in the spec.

## Spec references

- `specs/invariants.md` — I-A1..I-A6, I-L4, I-O6
- `specs/escalations/2026-12-11-proven-rules-not-enforced.md` — B3
- `verification/inplace_log_shard_kernel/`,
  `verification/inplace_audit_policy_kernel/` — the proofs
- `specs/architecture/enforcement-map.md` — I-A4 row, status UNBUILT
