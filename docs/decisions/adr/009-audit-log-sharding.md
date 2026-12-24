# ADR-009: Audit Log Sharding and GC

**Status**: Accepted
**Date**: 2026-04-17
**Context**: B-ADV-1 (audit log scalability)

## Decision

The audit log is **sharded per tenant** with its own archival lifecycle.

### Architecture

```
Audit subsystem:
  ├── Per-tenant audit shard (append-only, Raft-replicated)
  │   └── Contains: tenant events + relevant system events
  │   └── GC: events archived to cold storage after retention period
  │   └── Retention period: set by compliance tags (e.g., HIPAA = 6 years)
  │
  ├── System audit shard (cluster-wide operational events)
  │   └── Contains: node events, maintenance, non-tenant-scoped events
  │   └── GC: configurable retention (default 1 year)
  │
  └── Export pipeline
      └── Tenant export: filtered stream to tenant VLAN
      └── System export: to cluster admin's SIEM
```

### GC interaction with delta GC (I-L4)

- Each tenant audit shard tracks its own watermark per data shard
- Delta GC checks the relevant tenant audit shard's watermark
- A stalled tenant audit shard blocks delta GC only for that tenant's
  data shards (not cluster-wide)

## Rationale

- Single global audit log is a cluster-wide GC bottleneck (B-ADV-1)
- Per-tenant sharding: stalled export for one tenant doesn't block others
- Audit retention aligns with compliance (HIPAA 6yr, GDPR varies)
- Archived events move to cold storage (bulk-nvme pool) after active retention

### GC safety valve and backpressure (analyst backpass contention 2)

**Default behavior (safety valve)**: if a tenant's audit export stalls
for > configurable threshold (default 24 hours), data shard GC proceeds
anyway. The audit gap is logged, and the compliance team is notified.
Storage exhaustion is worse than an auditable gap.

**Per-tenant configurable**: tenants can enable **audit backpressure** mode.
When enabled, if the audit export falls behind, write throughput for that
tenant is throttled (reducing GC pressure at the source). This preserves
audit completeness at the cost of write performance.

| Mode | GC behavior | Write impact | Use case |
|---|---|---|---|
| Safety valve (default) | GC proceeds after timeout | None | Most tenants |
| Backpressure (opt-in) | GC waits; writes throttled | Slower writes | Strict compliance |

## Consequences

- More audit shards to manage (one per tenant + one system)
- Audit Raft groups are lightweight (small append-only logs)
- Archival pipeline is a background process
- Safety valve prevents storage exhaustion from stalled audit export
- Backpressure mode available for tenants with strict audit requirements

---

## Amendment (2026-12-13) — An unregistered audit consumer must not read as "nothing to wait for"

§29's *"Delta GC checks the relevant tenant audit shard's watermark"*
holds only once that shard is **registered** as a consumer. It is not,
and the omission fails **open**.

Measured 2026-12-11/13:

- the GC boundary is `min()` over *registered* consumers —
  `kiseki-log/src/watermark.rs:54` `gc_boundary()`, consumed at
  `raft/state_machine.rs:798` and `store.rs:457`
- the only consumer registered in production is `HYDRATOR_CONSUMER`
  (`raft_shard_store.rs:1467`)
- `"audit"` appears as a watermark key **only** in a `#[cfg(test)]`
  fixture (`raft_shard_store.rs:2363`)

So delta GC today advances without consulting audit at all, and I-A4 is
unenforced.

The architectural reason is not an omission in §29 but a direction
mismatch: **`kiseki-audit` never reads the delta log.**
`AuditStore::append(event)` is a *push* API called by whatever performs
an auditable action, so nothing in audit is positioned to advance a
consumer watermark.

**Amendment**: `min()` over registered consumers already gives
fail-closed behaviour once `"audit"` is registered — a missing or stale
consumer holds the boundary down. What must be added is that an
**unregistered** audit consumer is a *refusal to GC*, not an absence of
constraint. Phase 19d appends `audit_consumer_is_registered` as a
separate predicate for this, rather than weakening the existing
`audit_consumer_allows_delta_gc` (per the plan's decision 2: no frozen
predicate is edited).

Granularity is unchanged — per-shard, as §29 already specifies.

*Origin: this was the one point in the withdrawn ADR-052 that ADR-009 did
not already decide. ADR-052 restated §§29-33 without citing them and was
deleted; see `specs/escalations/2026-12-13-adr-frugality-review.md`.
Implementation remains Phase 20c.*

## Note (D29d-a, 2026-12-19)

The "GC" lines in the layout above conflict with `specs/theorem.md` §4
(A) ("𝒜 is append-only") and I-A1, which govern. Read them as follows:
archival moves an audit record to another storage tier and deletes
nothing. An archived record stays in 𝒜, stays under (D), and stays in
the tenant export. No audit record is deleted at any age. "Retention"
here means how long a record stays in the active tier. The watermark
that gates data-shard GC (§"watermark") is the *capture* watermark
(I-A4), not export progress; see `specs/implementation/enforcement-parity.md`
D29d.

## Amendment (2026-12-20): one audit group, one logical stream per tenant

**Owner's decision**, settling `specs/implementation/enforcement-parity.md`
D29d (c): this ADR said per-tenant Raft groups, and the code has one
group.

**Decision:**
- Audit is **one physical Raft group** (the D29a group). Each tenant has a
  **logical stream** in it.
- The system shard of §Architecture becomes the stream of records with no
  tenant scope.

What each stream keeps of the per-tenant design:
- **Its own capture watermark per data shard** (§"GC interaction"). A
  tenant stream that falls behind blocks delta GC only for that tenant's
  data shards, while the group itself is healthy (see "Given up"). I-L4, I-A4 and I-A5 are unchanged.
- **Its own retention,** set by compliance tags. "Retention" means time in
  the active tier, as the D29d-a note above says: nothing is deleted
  from 𝒜.
- **Its own export:** a filtered stream (`include_in_tenant_export`, I-A2).
  It is delivered on the tenant management endpoint, a network plane
  separate from cluster management and from data (D38a, D38b). I-A2's
  "delivered on tenant VLAN" is satisfied by deploying that endpoint on
  the tenant's segment.

**Given up:**
- The scaling rationale ("a single global audit log is a cluster-wide GC
  bottleneck"): every audit record now passes through one group.
- **Physical GC isolation.** The per-stream watermark isolates a tenant
  stream that falls behind *logically*. But if the one group is
  unavailable or slow, capture stalls for every tenant at once. Under the
  2026-12-13 amendment that holds delta GC down cluster-wide, fail-closed.
  That is B-ADV-1's failure mode, accepted here. I-A5's safety valve still
  bounds it per tenant.

Throughput, or isolation beyond one group, is a future amendment, to be
revisited when measured.

---

## Amendment (2026-12-24) — What may be in a record's text (I-A3)

The mechanized I-A3 says that no audit artifact holds a tenant's plaintext,
and an object's name is plaintext (`theorem.md` D12). Until now nothing
checked that: the text was a string, and each emitter formatted its own.

Architect default:

- A record's actor and description are `kiseki_audit::AuditText`. It is put
  together from pieces with `audit_text!`. A piece is fixed wording, a number,
  an id, or a string under a label that says where it comes from: `Typed`
  (somebody typed it for the record, such as a reason; it is quoted), `Named`
  (a name of the control plane or the hardware), `Reported` (a component's
  error or refusal) and `Principal` (who called). A string without a label
  does not compile.
- The label is a statement by whoever writes the emitter, and the compiler
  cannot check it. `verification/audit-sources.py` lists every labelled source
  and fails when one is added, until it is accepted there. The question to
  answer is: can this hold an object's name, a path, an attribute or content?
- The log's format does not change: the text is stored and sent as a string.
- A bucket's name may be in a record. A bucket is a namespace, which is
  control-plane configuration. The plaintexts of D12 are chunks and delta
  payloads.
