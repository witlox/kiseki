# The data-plane system master key is the constant `[0x42; 32]`

**Status** (2026-12-15): **open, owed to code** (Phase 24 step 6). Tracked
as GH #109; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (key management, ADR-003 / ADR-044)
**Severity**: **Critical** — every chunk DEK, the convergent nonce and the dedup key derive from a public constant.

---

## What is wrong

The gateway's system master key is `SystemMasterKey::new([0x42; 32], KeyEpoch(1))`, unconditional, at `crates/kiseki-server/src/runtime.rs` (HEAD). There is no production path that sources it from the keymanager.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #109):

- `I-K6` — clause (D), verdict UNBUILT
- `I-K21` — clause (D), verdict UNBUILT
- `I-T3` — clause (N), verdict UNBUILT

## Which layer is wrong

Code. The specs require system keys to be durable, secret system key material (`I-K21`, `I-K6`) and inaccessible to other tenants (`I-T3`); nothing in the spec admits a constant.

## Failing test owed

A real-cluster scenario that fails while the server derives chunk DEKs from a key any reader of the source knows, e.g. a test that decrypts a stored fragment with `[0x42; 32]`. Owed before the fix (step 6).

## Decision owed

Where the data-plane master key comes from at boot (keymanager fetch, sealed local file, or operator-supplied), and what a node does when it cannot obtain it.
