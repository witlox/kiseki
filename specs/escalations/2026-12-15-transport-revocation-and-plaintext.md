# Transport: no revocation check; Raft is plaintext; S3/NFS fall back to plaintext

**Status** (2026-12-15): **open, owed to code** (Phase 24 step 6). Tracked
as GH #339; the issue holds the evidence. This file records the
rows, the layer at fault and the decision owed.

**Date**: 2026-12-15
**From**: implementer (enforcement-parity Phase 24, steps 3–4)
**To**: architect (transport security, ADR-038)
**Severity**: **High** — authenticated transport is not enforced between nodes.

---

## What is wrong

`KISEKI_CRL_PATH` is parsed and never read; the Raft listener is built with `RaftRpcListener::new(addr, None)` and `set_tls_acceptor` has no caller; S3 and NFS accept plaintext under the documented downgrade knobs.

**Added 2026-12-15 (read, Phase 24 step 0):** the fabric TCP-framed
listener fails open. When `build_fabric_tls_server_config` fails, the
runtime logs a warning and binds the listener in **plaintext**
(`crates/kiseki-server/src/runtime.rs:3482`, HEAD, "TLS build failed,
falling back to plaintext"), on a cluster configured for mTLS. It must
refuse to start the listener instead. Not run.

## Obligation rows

From `specs/architecture/enforcement-map.md` (rows naming #339):

- `I-Auth1` — clause (N), verdict UNBUILT

## Which layer is wrong

Code. `I-Auth1` is Confirmed.

## Failing test owed

A scenario that presents a revoked certificate and requires refusal; one that requires Raft traffic to be TLS. Both fail today.

## Decision owed

Whether the plaintext fallbacks stay as documented downgrades or are removed, and the CRL source of record.
