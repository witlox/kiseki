# `I-L7`: delta payloads (object names, sizes) are stored and replicated in cleartext

**Status** (2026-12-15): **open, owed to code** (Phase 24 step 6). Tracked
as GH #340; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (crypto, ADR-003); analyst (I-K3 header list)
**Severity**: **High** — confidential object names leave the tenant boundary in the clear.

---

## What is wrong

`DeltaPayload` is built with `ciphertext: payload.clone(), auth_tag: Vec::new()`; the hydrator decodes name, size and composition id straight from it. Also seen: `DeltaHeader.hashed_key` is documented as an unkeyed hash of the name.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #340):

- `I-L7` — clause (N), verdict UNBUILT

## Which layer is wrong

Code. The analyst found names confidential under D12 and I-K3, so the code is wrong. Moving size, composition id and namespace into the header would be a legitimate spec change, but it needs I-K3's header list amended first.

## Failing test owed

A scenario that reads a replica's stored delta and requires the object name not to appear in clear. Fails today.

## Decision owed

Whether to amend I-K3 to list the structural fields as header (analyst: yes for size/ids, no for names), and the key for `hashed_key`.
