# The data-plane system master key is the constant `[0x42; 32]`

**Status** (2026-12-15): **decided (owner), owed to code** (Phase 24 step 6). Tracked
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

**Decided (owner, 2026-12-15).** ADR-007 already fixes the source: the
system key manager (the earlier ADR wins). The open half is decided as
fail-closed:

- **Never serve without the key.** The constant `[0x42; 32]` survives only
  behind an explicit development opt-in that logs loudly at boot.
- **Boot:** fetch from the key manager with backoff for a short window
  (about 30–60 s). On failure the node stays up, reports **not ready**,
  refuses data requests with a typed error, and keeps retrying in the
  background; it serves once the key arrives. No crash loop.
- **Readiness must mean it.** `/health` answers a constant "OK" today
  (`metrics.rs:1005`); it must reflect key presence.
- **Key manager lost after boot:** keep serving with the in-memory key; it
  does not expire, and crypto-shred is per tenant KEK, not the master key.
  A missed rotation fails closed per chunk.
- The key is held in memory only, zeroized on shutdown, never written
  unsealed.

Failing test first: a node started with no reachable key manager is not
ready and refuses a PUT; it serves after the key manager appears. Owed
before it: the key-manager fetch path, which does not exist yet.

## Prerequisite found missing (2026-12-16, starting the fix)

The decision fetches the key from the system key manager (ADR-007). Read
at HEAD, that has nothing to fetch from:

- **No `kiseki-keyserver`.** ADR-007's dedicated Raft group on dedicated
  nodes is not built: no binary, no deployment, no harness support.
  `kiseki-keymanager` holds the parts (`RaftKeyStore`, the openraft
  `KeyStateMachine`, `KeyManagerGrpc`), but nothing in production runs
  `RaftKeyStore`.
- **The in-process key store is per node.** `runtime.rs:621` opens a
  `PersistentKeyStore` under each node's own data dir, and a fresh store
  bootstraps its own random epoch 1. Each node would hold a different key,
  so it cannot be the data-plane master key: chunks sealed on one node
  would not open on another, and convergent chunk ids would differ.
- **No delivery channel.** `KeyManagerService.FetchMasterKey`
  (`kiseki-keymanager/src/grpc.rs:53`) deliberately returns empty
  `key_material`; its comment says storage nodes receive the key "via a
  secure bootstrap channel", which does not exist and which no ADR
  specifies.

So the fix needs a design decision first: how storage nodes obtain one
shared key (build the keyserver plus a delivery channel, amending ADR-007
for the channel; or an interim source). Asked of the owner, 2026-12-16.

**Decided (owner, 2026-12-16): option 1, build ADR-007.**

1. **Delivery:** `FetchMasterKey` returns the key over **mandatory mTLS**,
   admitting only callers with a fabric node certificate (the
   `SubmitControlCommand` check); a plaintext connection is refused.
   Recorded as an ADR-007 amendment, not a new ADR.
2. **Binary:** `kiseki-keyserver`, a new binary in the existing
   `kiseki-keymanager` crate.
3. **No migration** of data sealed under `[0x42; 32]` (pre-release); the
   dev opt-in may keep reading it locally.
4. **Test topology:** one keyserver per BDD cluster, three in the e2e
   compose; three-member behaviour tested in `kiseki-keymanager`.

Phases: (1) harden the key store: seal key material at rest per node,
mTLS between keyservers with no plaintext fallback, multi-node tests;
(2) the binary; (3) the delivery RPC and the ADR-007 amendment; (4) the
storage-node client with the fail-closed behaviour decided 2026-12-15;
(5) harness, compose, docs; (6) the obligation rows and Tier 2. Each
with a failing test first.

Deferred, filed 2026-12-16: external KMS/HSM-backed sealing for the
keyserver (auto-unseal) is GH #347; ADR-003 Rev 2, which (N) needs as well,
is GH #332 and follows the keyserver.
