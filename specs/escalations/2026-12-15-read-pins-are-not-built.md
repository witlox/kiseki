# Read pins are not built on the shipped path

**Status** (2026-12-28): **closed, built** (ADR-060; GH #333). Pins are on
the native API: `MakeReadPin`, `ReleaseReadPin`, `GetObjectByPin`,
`HeadObjectByPin` and `ListObjectsByPin`. The scenario owed is "A read pin shows a
namespace as it was, on every node" (`chunk-storage.feature`). What follows is
the state of 2026-12-15.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (view / read API)
**Severity**: Medium — a proven rule with no caller; no shipped read can hold a snapshot.

---

## What is wrong

`inplace_view_pin_kernel` and its bridge prove `I-V4`, but no shipped RPC acquires a pin: `view.proto`'s pin messages have no served implementation.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #333):

- `I-V4` — clause (I), verdict UNBUILT

## Which layer is wrong

Code. `I-V4` is a Confirmed invariant with a proof; the read API that would call it was never built.

## Failing test owed

A scenario that acquires a read pin through the shipped API and reads its snapshot after a later write. Fails today for lack of the RPC.

## Decision owed

Whether pins are in scope for the shipped surfaces now, and on which RPC.
