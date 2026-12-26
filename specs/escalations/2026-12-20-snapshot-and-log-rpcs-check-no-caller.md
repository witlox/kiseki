# Snapshot and log RPCs on the data port check no caller

**Status** (2026-12-20): **fixed under TLS; two follow-ups open** (2 is fixed, 2026-12-26).
- The LogService half was found in Phase D
  (`specs/findings/phase-d-adversarial.md` D-ADV-1) and never fixed.
- The AdminService half is new, found by the D38b architect pass.
- Both were verified by reading the code on 2026-12-20.
- Both are guarded since branch `parity/data-port-authz`; see "Fix" below.
- The adversary review of the fix found a third: the node's own
  `KeyManagerService` (see "Third service" below). It is guarded in the
  same change.

Clause: (I), tenant isolation, through I-Auth1 and I-T1. (D) for the
refcount and restore RPCs. These are inferred from what the RPCs do, not
traced end to end.

## Verified

- **Who can call.** Every gRPC service below is mounted on the one data
  listener, `KISEKI_DATA_ADDR` (`crates/kiseki-server/src/runtime.rs:3759-3760`,
  router at `:3968-4007` after the fix, bound at `:4245`). That listener admits any
  certificate the cluster CA signed, including tenant workload
  certificates (D38b design). Without TLS it admits anyone who can reach
  the port.
- **`AdminService`** (`crates/kiseki-server/src/admin_grpc.rs:75-112`):
  - `CreateSnapshot` checks nothing.
  - `RestoreSnapshot` checks only that `snapshot_id` is non-empty.
  - Neither reads the peer certificate.
- **`LogService`** (`crates/kiseki-log/src/grpc.rs`): none of its six RPCs
  reads the peer certificate. The six are `AppendDelta` (:380),
  `AppendChunkAndDelta` (:430), `ReadDeltas` (:445), `ShardHealth` (:477),
  `SetMaintenance` (:517) and `DecrementChunkRefcount` (:540).
  - The only grep hit for `peer_certs` is a `TODO` inside
    `auth_interceptor` (:374), which returns `Ok` unconditionally.
  - `auth_interceptor` is not attached: `LogServiceServer::new(LogGrpc::new(log_store))`
    (`runtime.rs:3759`).

## Inferred from the RPCs' purpose (not traced)

What a tenant certificate holder could do:
- put any shard into maintenance (`SetMaintenance`), refusing writes
  cluster-wide for that shard;
- decrement the refcount of any tenant's chunk (`DecrementChunkRefcount`),
  pushing live data toward GC;
- append to, or read deltas from, another tenant's shard
  (`AppendDelta`, `ReadDeltas`). Payloads are tenant-encrypted; the
  metadata exposure is not assessed;
- roll the cluster back to a snapshot (`RestoreSnapshot`), or trigger
  snapshot creation load (`CreateSnapshot`).

## Not fixed by D38b

Moving `AdminService` to the cluster management plane narrows who can
reach it. It does not add a check, and the plane is optional (ADR-026),
so on an unsplit cluster it stays on the data port. `LogService` stays
on the data plane because the gateway's append forwarder uses it node to
node (`kiseki-gateway/src/native/append_forwarder.rs`).

## Fix direction (as filed)

- **`AdminService`:** under TLS, require the cluster-admin role, the same
  as `StorageAdminAuthz`.
- **`LogService`:** under TLS, require the fabric node role for every RPC.
  Callers:
  - the node-to-node forwarder;
  - no `kiseki-client` path (it uses only `GatewayDataService`);
  - the e2e suite, which uses plaintext channels (`tests/e2e/conftest.py:63`)
    and so keeps the plaintext posture.
- Each guard needs a falsifying test with a tenant certificate, and a
  mutant.

## Fix (2026-12-20)

`StorageAdminAuthz` gains a pluggable per-RPC check (`StorageAdminAuthz::guarding`).
With TLS configured, `runtime.rs` mounts:
- `LogService` behind `authorize_log_service`, which admits a fabric node
  certificate (`verify_fabric_san`) and nothing else;
- `AdminService` behind `authorize_admin_service`, which admits exactly the
  admin OU. SRE roles and fabric nodes are refused.

Without TLS both stay open. That is the posture of every other RPC on a
plaintext server; the BDD clusters run plaintext.

**Tests:**
- `log_service_admits_fabric_nodes_only`: tenant, admin and anonymous
  callers are refused on four RPCs.
- `admin_service_admits_cluster_admins_only`: tenant, SRE, fabric node
  and anonymous callers are refused.
- `the_guard_applies_its_own_check`.

**Mutants**, all killed:
- `I-Auth1-log-service-fabric-only`;
- `I-Auth1-admin-service-cluster-admin-only`;
- `I-Auth1-guard-uses-its-check`. Its first test survived it, because the
  StorageAdmin table also refuses a certificate-less request. The test
  now also passes a request through a permissive check.

## Third service: the node's KeyManagerService (adversary finding 1)

- The node's `KeyManagerService` (`runtime.rs:3754`) was mounted on the
  data router unguarded.
- It runs with `delivering: false`, and its `require_role` returns `Ok`
  whenever it is not delivering (`kiseki-keymanager/src/grpc.rs:73-75`).
- So a tenant certificate could call `RotateSystemKey` and persist a new
  epoch on every call (`persistent_store.rs:156-172`). `CurrentEpoch` and
  `Health` were open as well.
- Whether that store feeds the data path was not traced.
- The D38b sweep that found the first two did not cover this service.

**Fix.** With TLS, `authorize_key_service` applies the role table of the
keyserver's own delivering handler:

| RPC | Admits |
|---|---|
| `RotateSystemKey` | keyserver certificates |
| `FetchMasterKey` | fabric nodes |
| `CurrentEpoch`, `Health` | either |
| anything else | refused |

- Each role is read with `unique_cluster_role_id`, so a certificate
  naming two ids is refused.
- Key delivery stays off: `FetchMasterKey` on a node still returns no
  material.
- Test: `key_service_applies_the_keyserver_role_table`.
- Mutants, both killed: `I-Auth1-key-rotate-keyserver-only` and
  `I-Auth1-key-table-closed`.

**Second door to `RestoreSnapshot`, not a hole.** The HTTP admin bridge
reaches the same `BackupManager::restore_snapshot`
(`web/admin_extra.rs:3304-3321`). It sits behind `admin_required`
(`web/api.rs:252-256`), which uses the bearer token `KISEKI_ADMIN_TOKEN`
and fails closed with a 503 when the token is unset (`web/auth.rs:198-219`).
That is a different credential model; a tenant certificate does not
open it.

**`StorageAdminAuthz::new` is pinned** (adversary finding 2):
- Test: `new_guards_with_the_storage_admin_table`.
- Mutant: `I-Auth1-new-keeps-storage-admin-table`, killed.

## Still open

1. **The runtime mounting: pinned at Tier 2 (2026-12-20).**
   - The `@integration` scenario "A tenant certificate reaches no
     node-internal service on the data port" (`authentication.feature`)
     starts a 1-node mTLS cluster. A tenant certificate is refused all
     three services; a fabric node and a cluster admin are not refused.
   - Mutants `I-Auth1-runtime-mounts-log-guard`, `-admin-guard` and
     `-key-guard` each serve one service unguarded under TLS. Each fails
     the scenario.
   - What follows is the record as filed, kept as history:
   - No unit test starts a TLS server and calls these services with a
     tenant certificate.
   - Inferred, not run: mutating the `if cfg.tls.is_some()` mounting in
     `runtime.rs` survives the `kiseki-server` unit tests. Tier 2 was not
     run against such a mutant.
   - Tier 2's mTLS `ClusterHarness` already issues per-role certificates
     (`start_mtls_with`, `acceptance/tests/steps/auth.rs:699-1081`), so a
     tenant-certificate scenario for all three services fits there. Owed.
2. **The append forwarder cannot reach a leader under TLS.** **Fixed 2026-12-26:**
   it speaks TLS as this node and takes only a storage node for an answer.
   - `ProxyClient` always dials `http://{addr}`
     (`kiseki-gateway/src/native/proxy_client.rs:213`).
   - A TLS data listener refuses plaintext, so `ProxyAppendForwarder`
     (`append_forwarder.rs:44-53`) fails on a TLS cluster. This was true
     before the guard.
   - When it is given TLS it must present the node certificate
     (`peer_client_tls`, `runtime.rs:209`) so the new guard admits it.
3. **Per-tenant checks inside LogService** (I-T1: a node forwarding for
   tenant A may not append to tenant B's shard) are not added. The guard
   admits any fabric node for any shard.
