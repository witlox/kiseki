# ADR-017: Dedup Refcount Metadata Access Control

**Status**: Accepted. **Rev 2** accepted 2026-12-15 (`theorem.md` §7 G38).

## Revision history

- **Rev 2** (2026-12-15).
  - **What Rev 1 said:** chunk metadata carries no per-tenant attribution,
    and the cluster admin cannot see which tenants reference which chunks.
  - **Why that was wrong:** no invariant required it, and the soll rules
    it out. Shards are single-tenant, and a delta's cleartext header names
    its shard (`I-K3`), so every chunk reference is attributable to its
    tenant.
  - **The decision (owner):** attribution is declassified explicitly in
    `theorem.md` D12. This ADR now promises what the soll does: content
    stays hidden, while refcount and attribution are visible.
- **Rev 1** (2026-04-17): total refcount only, without per-tenant
  attribution.
**Date**: 2026-04-17
**Context**: B-ADV-2 (cross-tenant dedup refcount metadata)

## Decision

**Rev 2.** Chunk refcount metadata is system-visible and may be keyed by
tenant (`cluster chunk state`, keyed by `(tenant_id, chunk_id)`). Tenant
attribution is **declassified**, not protected (`theorem.md` D12, §7 G38).
What stays hidden is content: names, attributes and chunk plaintext
(`I-K3`, (N)).

The rest of this section is Rev 1 and is kept as the record of what was
decided then. Its attribution claims are superseded.

### Mechanism

```
ChunkMeta:
  chunk_id: abc123
  total_refcount: 3      ← visible to system
  per_tenant_refs: N/A   ← NOT stored

Tenant attribution is in the composition deltas:
  org-pharma/composition-X references chunk abc123   ← encrypted in delta payload
  org-biotech/composition-Y references chunk abc123  ← encrypted in delta payload
```

### Access control

- Cluster admin can see: chunk_id, total_refcount, pool, EC status
- Cluster admin CANNOT see: which tenants reference which chunks
  (this information is in tenant-encrypted delta payloads)
- System dedup process: compares chunk_ids (in the clear for dedup),
  but does not record which tenant triggered the dedup match

### Residual risk

- Total refcount > 1 reveals that SOME dedup occurred, but not who
- Timing side channel: a dedup hit is faster than a full write. An
  observer who can measure write latency precisely could infer dedup.
  Mitigation: add random delay to normalize write timing (optional,
  configurable per tenant).

## Consequences

- No per-tenant refcount tracking in chunk metadata
- Refcount decrement on crypto-shred: the crypto-shred process walks
  the tenant's compositions (decrypted with tenant key during shred)
  to identify which chunks to decrement
- This is slower than a per-tenant refcount lookup but only happens
  during crypto-shred (rare operation)
