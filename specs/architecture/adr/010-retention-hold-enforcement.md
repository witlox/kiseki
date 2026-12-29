# ADR-010: Retention Hold Enforcement Before Crypto-Shred

**Status**: Accepted
**Date**: 2026-04-17
**Context**: B-ADV-4 (retention hold ordering race)

## Decision

Compliance tags that imply retention requirements **automatically create
retention holds** when data is written. Crypto-shred checks for active
holds before proceeding.

### Mechanism

1. When a namespace has compliance tags (HIPAA, GDPR, etc.), the control
   plane derives retention requirements from the tag.
2. A **default retention hold** is automatically created for the namespace
   with the TTL mandated by the compliance regime.
3. Crypto-shred for a tenant checks all namespaces for active holds:
   - If holds exist: crypto-shred proceeds (KEK destroyed, data unreadable)
     but physical GC is blocked (correct behavior).
   - If no holds exist AND compliance tags imply retention: crypto-shred
     is **blocked** with an error requiring explicit override.
4. Override requires `force_without_hold_check: true` + audit log entry
   documenting the override and the reason.

### Compliance tag → retention mapping (configurable)

| Tag | Default retention | Source |
|---|---|---|
| HIPAA | 6 years | 45 CFR §164.530(j) |
| GDPR | Per DPA agreement | No fixed minimum |
| revFADP | Per data controller policy | Swiss FDPA Art. 6 |

## Consequences

- Retention holds are created automatically, reducing risk of human error
- Crypto-shred with override is audited (compliance team can review)
- Tenant admin can extend holds but not shorten below compliance minimum

## Amendment (2026-12-29): how the check is made

§3 and §4 of the mechanism are built; §2, the hold that a tag makes by itself, is not.

- **Who asks.** The keyserver destroys the keys, so it asks, when the shred is about to run: for the
  tenant's own shred and for a break-glass one. It asks the storage cluster (ADR-025, amendment of
  the same day) and takes no answer for a refusal. It takes the first usable answer of any
  node. That a node runs on its own, or that the cluster has no namespace of the tenant, is not
  usable: a node with an empty disk and no peers, and another cluster, say the same. Where the
  keyserver knows of one node only, that node may be on its own.
- **What is checked.** Each namespace by itself: it has to be retained if its own tags or its
  tenant's say so, and is held by a hold on it or on the tenant. One that has to be retained and is
  not held stops the shred of the tenant, whatever holds the others have.
- **The override** (`force_without_hold_check`) takes a reason, and both are in the record that is
  made before the keys are destroyed. A break-glass request may be run for 30 days after its
  window, so an override that was agreed to is not one for later data. For a break-glass shred it is part of the proposal, and an
  approval or acknowledgement that does not name it is refused: nobody agrees to it unknowingly,
  and nobody can add it when the shred runs. That a break-glass shred is due does not imply it.
- **Until §2 is built** a tenant with such a tag needs a hold that is set by hand, or the override.
- A hold that is released, or a tag that is given, after the answer is not seen. The shred is
  proposed to the key group right after it. If the group has no quorum then, it can commit later.
- `ProposeTenantShred` asks too, and says if the shred would be refused as things are.
