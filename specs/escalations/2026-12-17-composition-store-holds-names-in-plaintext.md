# The composition store persists object names in plaintext (I-L7)

**Status** (2026-12-23): **resolved**, built in PR #532 (I-L7 WIRED). D26e chose (b) with sealed values (2026-12-18); design in `specs/implementation/enforcement-parity.md`, "I-L7: sealed names in the composition store".
**From**: implementer (enforcement-parity Phase 26 step 3, #340)
**Clause**: (N), lemma `I-L7`.

## What was observed

- Scenario "No object name reaches a device unsealed (I-L7)"
  (`key-management.feature`), single node.
- An S3 PUT is made under a marker name. After a graceful stop the
  marker is found in `<data>/composition-meta/0.jnl`.
- #340's premise (delta payloads stored unsealed) is stale. The delta log
  is sealed by `SealedLog` and `SealedForwarder`. But the hydrator opens
  those payloads and the composition store persists names and
  attributes in the clear.

## Why it is a defect

`theorem.md` D12 declassifies the **length** of a delta payload (names,
attributes, inline data), not its content. `I_L7` requires every device
artifact to keep tenant payload confined. ADR-003 settles only that the
wrapped chunk secrets in the composition store stay opaque. Nothing
settles names.

## Decision owed (D26e, architect)

- (a) Seal each composition-store value per tenant. Opening it on read
  needs the tenant KEK through the existing cache, so lookups and
  listing pay one open per entry.
- (b) Key lookups by a keyed hash of the name, and hold the name sealed
  for listing only.
- (c) Amend: the composition store is inside the node's trust boundary
  and I-L7 scopes to the log. This weakens (N) and needs an analyst
  G-entry.

## Also seen

The log's gRPC `AppendDelta` wraps the raw log store, not `SealedLog`
(`runtime.rs:3474`). It stores whatever payload a caller sends, and
relies on the forwarder having sealed it. A check that a payload parses
as a sealed delta (`parse_sealed_delta`) would fail closed without a key.
