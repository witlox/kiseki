# ADR-051: Chunk → namespace attribution so retention holds veto GC (I-C2b)

**Status**: Proposed.
**Date**: 2026-12-11.
**Deciders**: Architect. Adversarial review required before implementation.
**Context**: ADR-028 (external tenant KMS), ADR-040 (persistent metadata
stores), ADR-044 (convergent encryption for dedup — bears directly on whether
a chunk *can* have a single namespace), I-C2b (retention hold vetoes GC),
I-K9/I-K14 (compliance tags), I-X2 (tenant-isolated dedup). Raised by the
2026-12-11 boundary audit: escalation finding B2.

---

## Problem

**A retention hold does not stop garbage collection.** An operator can set a
litigation or HIPAA hold on namespace `trials` and the GC task will reclaim
every refcount-0 chunk in it on the next pass.

The proven rule `can_gc_chunk_with_hold(refcount, is_held) = refcount == 0 &&
!is_held` (`tenant_policy_kernel.rs:132`) is correct and has no caller. The
cause is **two disjoint hold registries**:

| | Written by | Read by |
|---|---|---|
| **namespace** holds | `SetRetentionHold` RPC (`kiseki-control/src/grpc/control_service.rs:366` → `retention.set_hold(hold_id, ns_id)`) | nothing in production |
| **per-chunk** holds | `ChunkOps::set_retention_hold` — **no production caller** | the live GC path (`kiseki-chunk/src/store.rs:704`, `persistent_store.rs:962`) |

So the registry the operator writes is not the registry GC reads, and the
bridge between them cannot currently be built in either direction:

- **Push** (fan out namespace hold → per-chunk holds at set time) is blocked by
  the architecture: `arch-check` forbids `kiseki-control` from depending on
  `kiseki-chunk`, so the RPC handler cannot reach `ChunkOps`.
- **Pull** (GC checks whether a chunk's namespace is held) is blocked by the
  data model: **chunk entries carry no `namespace_id`.** There is no join key.

`kiseki-server` depends on both crates and could host a bridge, but it still
needs the chunk → namespace mapping that does not exist.

## Decision

**Attribute chunks to namespaces, and have GC pull-check holds.**

1. **Chunk records gain a namespace reference.** The unit is the *composition*
   that references a chunk, not the chunk itself (see the dedup problem below),
   so the attribution is a set: `held_by_namespaces` is derived from the
   referencing compositions rather than stored on the chunk.
2. **GC consults holds via a pull check**, not a push fan-out. A hold then
   takes effect immediately for all current and future chunks in the namespace,
   including ones written after the hold was placed — which is what a legal
   hold means. A push fan-out would cover only chunks existing at set time,
   which is the wrong semantics and silently so.
3. **The bridge lives behind a trait owned by the data path.** `kiseki-chunk`
   declares a `RetentionOracle` (`fn namespace_is_held(&self, ns: NamespaceId)
   -> bool`); `kiseki-server` injects an implementation backed by the control
   plane's registry. This respects `arch-check` — the dependency points from
   the data path to an abstraction, not from control to data.
4. **`can_gc_chunk_with_hold` becomes the gate** in both `store.rs` and
   `persistent_store.rs`, replacing the bare `retention_holds.is_empty()`.

### The dedup complication

ADR-044's convergent encryption means **one chunk may be referenced from
several namespaces**. Chunk ID is `HKDF`-derived from content, and cross-tenant
dedup is the default (`DedupPolicy::CrossTenant`). So "the chunk's namespace"
is not well defined, and a naive `namespace_id` column would be wrong.

Therefore: a chunk is GC-eligible only when **no referencing namespace holds
it**. With `refcount` already tracking references, the hold check must be over
the set of referencing namespaces — implying a reverse index
(`chunk_id → {namespace_id}`) or that the refcount decrement path records which
namespace released the reference. This is the main implementation cost and the
main design risk.

For `DedupPolicy::TenantIsolated` namespaces the chunk ID is HMAC-keyed per
tenant, so the set is a singleton and the check is cheap. The expensive case is
exactly the cross-tenant dedup default.

## Alternatives considered

**A. Push fan-out at hold-set time.** Enumerate the namespace's chunks and set
per-chunk holds. Rejected: wrong semantics (misses chunks written after the
hold), O(chunks) per hold, and it needs the same chunk→namespace mapping to
enumerate.

**B. Disable dedup for namespaces under hold.** Sidesteps the many-namespaces
problem. Rejected: it changes storage behaviour as a side effect of a legal
operation, and does nothing for chunks already deduped before the hold.

**C. Refuse GC entirely while any hold exists anywhere.** Trivially correct and
trivially safe. Rejected as a long-term answer — one hold on one namespace
stops reclamation cluster-wide — but it is a defensible **interim** measure and
is much better than today's silent non-enforcement.

**D. Treat holds as advisory and audit violations after the fact.** Rejected: a
retention hold is a compliance control; detecting the violation after the data
is gone has no remedy.

## Consequences

**Positive.** I-C2b becomes enforced. Hold semantics become correct for
future writes, not just existing chunks. One registry instead of two.

**Negative.** A reverse index or namespace-tagged refcount is real work in the
hottest metadata path, with a persistence-format change. The pull check adds a
lookup to the GC inner loop — it should be a cached snapshot of held
namespaces, not a per-chunk RPC. Cross-tenant dedup plus per-namespace holds
are in genuine tension: a held namespace pins chunks that other namespaces also
reference, so held data is not reclaimable even for unrelated tenants.

**Neutral.** Alternative C is available as a stop-gap with a one-line change
and no format impact, if compliance exposure needs closing before this lands.

## Open questions

1. Reverse index `chunk_id → {namespace}`, or namespace-tagged refcount
   decrements? The latter avoids a new index but changes every
   release/decrement site.
2. Does a hold on namespace A legitimately pin bytes that namespace B also
   references, and is that acceptable to tenants under quota?
3. Does the hold check belong in `can_gc_chunk_with_hold` (keeping the proven
   predicate) or does the predicate need a new conjunct for "any referencing
   namespace held"? Per `cargo anneal skill spec-authoring`, do not weaken the
   existing spec — add to it.
4. Should `SetRetentionHold` fail closed today, given it currently reports
   success while enforcing nothing?

## Spec references

- `specs/invariants.md` — I-C2b, I-K9, I-K14, I-X2
- `specs/escalations/2026-12-11-proven-rules-not-enforced.md` — B2
- `specs/architecture/adr/044-convergent-encryption-for-dedup.md` — why a
  chunk has no single namespace
- `verification/inplace_tenant_policy_kernel/` — the proof
