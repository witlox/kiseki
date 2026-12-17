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

## Phase 1: the key group hardened (2026-12-16)

Done, each with a failing test first
(`crates/kiseki-keymanager/tests/keyserver_group.rs`):

- **Sealed at rest.** Red first: epoch 1's key was found in plaintext in
  the fjall journal (`raft/keymanager/0.jnl`). The generic fjall log
  store gained an optional `RecordSealer` (`kiseki-raft`
  `fjall_log_store.rs`). The key group's store seals every record,
  entries and meta alike, with AES-256-GCM under a key HKDF-derived from
  the node identity and node id (`raft/at_rest.rs`). The AAD names the
  keyspace and slot. A sealed store refuses a plain record and a plain
  store a sealed one. Persistence without an identity no longer exists
  (`KeyGroupStorage`). Shard logs are unchanged: they set no sealer.
- **Restart keeps every epoch.** A member reopened on its sealed log
  serves the same keys.
- **The key group never snapshots** (`SnapshotPolicy::Never`). Its state
  machine is in memory, so under the shared default (snapshot every
  4,000 entries, then purge) a restart after a purge would have lost the
  purged epochs, against I-K21. The log grows by one entry per rotation.
- **Multi-member formation fixed.** Red first: `new()` never started the
  member's Raft listener, and every member called `client_write`, which
  only the leader may do. Now each member listens on its own address,
  the lowest id initializes, and the leader creates epoch 1 only if the
  group has none after a linearizable read. Three members agree on one
  key; after the leader is stopped the two survivors elect, rotate, and
  agree on epoch 2.
- **mTLS only.** A multi-member group without `KeyGroupTls` is refused
  (`KeyManagerError::Misconfigured`, added to `error-taxonomy.md`). A
  member presenting a certificate from another CA never receives a key;
  falsified by giving it a cluster-CA certificate, which then got the key
  in 0.17 s.

Owed, found in phase 1:

- **Admission is CA-only.** The listener accepts any cluster-CA
  certificate, so a storage node can send Raft RPCs to the key group.
  Phase 3 must distinguish keyserver certificates from node ones, for
  both the Raft listener and `FetchMasterKey`.
- **Writes go to the leader only.** `rotate` on a follower returns
  `Unavailable`; the keyserver's admin path must forward or redirect.
- The storage nodes' own shard-log Raft was plaintext; since 2026-12-16
  it runs over mTLS when TLS is configured (GH #339).

## Phase 2: the `kiseki-keyserver` binary (2026-12-16)

`crates/kiseki-keymanager/src/bin/kiseki-keyserver.rs` over
`src/keyserver.rs`. Config from the environment (table in the module
docs): node id, `id=host:port` peers, gRPC address (default 9400), data
dir, cluster CA, certificate and key are all required except peers
(single member) and the address. It joins the key group (sealed log,
mTLS Raft), waits for the current epoch, then serves
`KeyManagerService` over mTLS with a required client certificate. No
plaintext or in-memory mode.

Tested as a process (`tests/keyserver_binary.rs`): serves
`CurrentEpoch` and `RotateSystemKey` over mTLS; refuses a client
without a certificate and a plaintext client (falsified by dropping the
client CA, which let the anonymous client through); exits non-zero
without TLS material; restarted on the same data dir it still serves
epoch 2. `FetchMasterKey` still returns no key material: delivery is
phase 3. Operator docs and the port map are phase 5.

## Phase 3: delivery and roles (2026-12-16)

Settled in an amendment to ADR-007 (no new ADR; ADR-003 had already
decided that the keyserver serves the master key to authenticated
storage processes). The phase 1 item "admission is CA-only" is closed.

- `kiseki-transport` `roles.rs`: `cluster_role_id` reads
  `spiffe://cluster/<role>/<id>` through `SpiffeId`;
  `RoleClientVerifier` and `RoleServerVerifier` wrap the WebPKI verifiers
  and fail the handshake on a wrong role. `TlsConfig` gained
  `server_config_requiring_client_role` and
  `client_config_requiring_server_role`. Existing builders are unchanged.
- Key-group Raft requires `keyserver` on both ends. A storage-node
  certificate signed by the cluster CA cannot join (test; killed by a
  mutant that skips the role in both verifiers).
- `KeyManagerGrpc::delivering` (the keyserver only): `FetchMasterKey`
  returns the 32-byte key to `fabric` certificates; `RotateSystemKey` is
  `keyserver`-only; tenant and role-less certificates get
  `PERMISSION_DENIED`. `KeyManagerGrpc::new` (the storage server's own
  UI-facing instance) still returns no key material. Process test; killed
  by a mutant that skips the per-RPC role check.
- The keyserver refuses to start with a certificate lacking the
  `keyserver` role.
- Restart delivers byte-identical key material for epoch 1.

Still owed: the response buffer carrying the key is not zeroized after
tonic encodes it; follower write forwarding. Next: phase 4, the storage
node fetching its key and failing closed.

## Phase 4: open question found (2026-12-16)

The storage-node consumers of the key can all take it late (gateway
seal/open at `mem_gateway.rs` 1245/2108/2939, the dedup HMAC key,
`SigningKeys::rotate`, the pNFS MAC key behind an `RwLock`), so the
decided behaviour (up, not ready, typed refusal, background retry) is a
contained refactor. But a node fetches its key only with a `fabric`
certificate, and the BDD clusters, the single-server harness and the
default compose run plaintext with no node certificate
(`ClusterHarness::start_mtls` and `docker-compose.3node-tls.yml` are the
exceptions). "One keyserver per BDD cluster" therefore also means a
certificate for every test node. Put to the owner before phase 4.

**Decided (owner, 2026-12-16): a separate keyserver-client certificate.**
Storage nodes authenticate to the keyserver with
`KISEKI_KEYSERVER_CA_PATH` / `_CERT_PATH` / `_KEY_PATH`, falling back to
the node's own TLS files (production needs nothing extra). Test harnesses
issue one `fabric` certificate per node and run one real keyserver per
cluster; the data plane of plaintext test clusters stays plaintext.

## Phase 4: the storage node fetches its key and fails closed (2026-12-16)

Done in code (commits `122eb3d3`, phase 4a, and the phase 4b commit):

- `kiseki-server` has no production master-key constant any more. Boot
  reads `KISEKI_KEYSERVER_ADDRS` and the client certificate
  (`KISEKI_KEYSERVER_CA_PATH` / `_CERT_PATH` / `_KEY_PATH`, else the
  node's TLS files) and fetches the current key over mTLS
  (`master_key.rs`, `kiseki-keymanager` `keyserver_client.rs`). The
  client refuses a server certificate without the `keyserver` role.
- With no key after `KISEKI_MASTER_KEY_BOOT_WAIT_SECS` (default 45 s)
  the node comes up not ready: `/health` answers 503, the gateway
  refuses every read and write with `ServiceUnavailable` (S3: 503 +
  `Retry-After` on every path, `gateway_error_fallback`), and a
  background task keeps trying. When the key arrives it is installed in
  the gateway (with the tenant dedup key), and replaces the native
  signing keys and the pNFS layout MAC key outright. Those two start
  from a random ephemeral key at boot because their consumers need one
  to exist; it never seals data.
- `[0x42; 32]` remains only behind `KISEKI_DEV_INSECURE_MASTER_KEY=1`
  with no keyserver configured, logged at error level. Used by
  `kiseki-profile` only.
- Harnesses: one real keyserver per BDD cluster and per single-server
  harness (`keyserver_fixture.rs`), a `fabric` certificate per node.
  `make` builds `kiseki-keyserver` (target `runtime-bins`, now phony: the
  old file target rebuilt `kiseki-server` only when it was missing), as
  do `ci.yml`, `bdd.yml` and `release.yml`.

Tests: scenario "A storage node without its master key is not ready and
refuses data" (`key-management.feature`, `@smoke`), red first (PUT gave
500, not 503), then green; killed by a mutant falling back to the
constant key (`/health` 200 without a key). Client impostor test killed
by dropping the role check. `make` green: Tier 1 2,745 + 120, smoke 252.

Still owed:
- A rotated key is not picked up after boot. A node holds one key; chunks
  sealed under a later epoch fail closed on it.
- The key response buffer on the keyserver is not zeroized; follower
  write forwarding.

## Phase 5: compose and operator docs (2026-12-16)

- `docker-compose.keyserver.yml` (included by `docker-compose.yml`,
  `docker-compose.3node.yml`, `docker-compose.3node-tls.yml`): three
  keyservers on 9400 (gRPC) / 9401 (Raft), internal only, plus a one-shot
  `keyserver-pki` container running `tests/e2e/gen-keyserver-pki.sh`
  (CA, `ks-N` keyserver certificates, one `fabric` certificate per
  node). Storage nodes depend on the keyservers being healthy, and their
  healthcheck is now `/health` (200 only with a key), not a bound port.
  `Dockerfile.server` ships both binaries.
- **Found and fixed on the way:** Raft over TLS accepted only IP-literal
  peer addresses (`kiseki-raft` `tcp_transport.rs`, four dial sites), so
  any hostname peer list failed with "invalid Raft peer address": the
  key group's in compose, and the existing `docker-compose.3node-tls.yml`
  shard Raft (`kiseki-node1:9300`), which therefore cannot have formed a
  group under TLS. IPv6 peers were broken the same way. Now
  `tls_server_name`: IP literal → IP SAN, else DNS SAN; unit-tested.
- Docs: `docs/api/environment.md` (node and keyserver variables, examples),
  `docs/admin/deployment.md` (services, ports 9400/9401, `/health`),
  `/health` meaning in `troubleshooting.md`, `dashboard.md`, the ADR-049
  runbook.

**Checks run:** a local three-member keyserver group with hostname peers
(`localhost:1940N`), on certificates from `gen-keyserver-pki.sh`, plus a
real `kiseki-server`: `/health` 200 after 2 s, S3 PUT/GET round trip.
Before the transport fix the same run failed with "invalid Raft peer
address" and the node stayed 503. `docker compose config` passes for all
three files. `make` green: Tier 1 2,746 + 120, smoke 252.

**Not run:** the compose stacks themselves. `docker compose build` fails
in this environment before reaching Kiseki: `deb.debian.org` resolves to
`0.0.0.0` inside the build (`apt-get` exit 100). Tier 3 stays unmeasured,
as it has been since 2026-05-05.

## Owed items filed (2026-12-16)

Not landed before phase 6 (decision in `enforcement-parity.md`):
GH #358 rotation after boot, GH #359 keyserver zeroize and follower
forwarding, GH #360 single-server harness PDEATHSIG.

## Phase 6: obligation rows (2026-12-16)

- **I-K21 → WIRED.** Two new tests in `keyserver_group.rs`: a member
  that lost its disk is restored and votes again;
  `compaction_never_loses_an_epoch` (slow, ~20 s) restarts after 1,100
  rotations with snapshots forced every 3 entries. Mutant
  `verification/mutants/I-K21.patch` (drop `SnapshotPolicy::Never`):
  killed, the restarted member refuses to start.
- **I-K6 stays UNBUILT, now reachable** (#358, corrected there): a node
  restarted after a rotation holds only the new epoch and
  `open_envelope` does not select by `system_epoch`, so chunks sealed
  under the earlier epoch fail closed on it.
- **I-T3 stays UNBUILT** against #332 only: every node holds the system
  master key and derives any tenant's DEK from it alone.
- **I-K12 → PARTIAL** (not a safety lemma; family table). For the
  analyst: I-K12's "unavailability blocks all chunk writes cluster-wide"
  is contradicted by the owner's decision that a node keeps its key in
  memory when the keyserver goes away after boot. Only booting nodes
  block. The invariant text should say so; not amended here.
