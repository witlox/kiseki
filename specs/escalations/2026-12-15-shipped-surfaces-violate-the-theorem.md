# Shipped behaviour that violates the theorem, hidden by the docs

**Status** (2027-01-02): **§1 is settled, and every report of §2 was looked at again (2027-01-02).** Still so: times that a client sets are dropped, metrics that nothing counts, no evacuation because of SMART, and no more than one key provider (Vault). The docs say each of them. Row 8: the backup that held no data was taken out, with
its route and its button (#708). Row 9, the last one: a server refuses other programs of its user,
and watches for what would let one look anyway (ADR-018, amendment of 2027-01-02).

**Earlier status** (2026-12-26): **open for some rows of §1.** Fixed: 2, 3, 4, 5
(GH #109), 6 (GH #363: `kiseki-admin keys shred` reaches the keyserver;
`kiseki-crypto/src/shred.rs` still has no production caller), 7, 10 (a role
is read only from what the server established, 2026-12-18) and 11; and 1
(ADR-058: over TLS S3 judges each request by its signature or certificate).
Open: 8 and 9. The rows of §2 were not looked at again.

**Date:** 2026-12-15
**From:** auditor (docs staleness audit — four read-only auditors over
`docs/guide`, `docs/api`, `docs/admin`, `docs/operations`,
`docs/architecture`, `docs/security`, `docs/performance`)
**To:** architect, implementer
**Severity:** eleven defects **verified against source** by the orchestrator
(§1), seven of them against safety clauses of `specs/theorem.md`. Further
defects reported by the auditors and **not re-verified** (§2).

## Why this is an escalation and not a doc fix

The audit was asked to find stale docs. For these items the docs describe
the specified behaviour and the code is what falls short. Rewriting the docs
to match the code would publish defects as features; fixing the code is out
of scope for a docs pass. None of these was recorded in `specs/escalations/`
before this file (searched for `fallback_tenant`, `resolve_tenant`,
`FILE_SYNC`, `op_commit`, `connect_plaintext`, `ops_maintenance`; no hits).
Defects already tracked elsewhere are listed in §3, not duplicated.

## 1. Verified (source read 2026-12-15)

| # | Defect | Clause | Evidence |
|---|---|---|---|
| 1 | **S3 authentication is not enforced.** *Fixed 2026-12-26 (ADR-058, GH #117).* The router gets an empty key store; the only SigV4-verifying function is dead code; every handler acts as the bootstrap tenant | (N) | `runtime.rs:2710` `AccessKeyStore::new()`; `s3_server.rs:88-89` `resolve_tenant` is `#[allow(dead_code)] // wired when per-request auth middleware is added`; 26 uses of `fallback_tenant` |
| 2 | **NFSv4 acknowledges buffered data as stable.** *Fixed 2026-12-23: WRITE answers `UNSTABLE`, COMMIT stores the file and calls `fsync_pending()`.* WRITE buffers in memory and replies `FILE_SYNC`; COMMIT is a no-op; data is flushed only on CLOSE | (D) | `nfs4_server.rs:1193-1198`; `:2504-2532` ("#50 fix: COMMIT is a no-op for the flush path") |
| 3 | **Raft runs over plaintext, unauthenticated TCP.** **Fixed 2026-12-16 (GH #339) when TLS is configured:** mTLS with the storage-node role and the CRL; still plaintext without TLS (dev profile). | (N); and Ax-F1 ("no Byzantine behaviour on consensus paths") has nothing behind it — any host that reaches the port can speak Raft | `raft_shard_store.rs:454-456`: "TLS is not plumbed into kiseki-log's transport yet (the Raft network uses plaintext `TcpNetworkFactory::new`)". The auditor reports the key-manager and audit Raft stores are the same (not re-verified) |
| 4 | **The audit log is in memory.** *Fixed in code 2026-12-21 (D29a 2d-3c): the server's audit store is the replicated, durable audit Raft group; the in-memory `AuditLog` remains only in tests. Tested by unit tests and Tier 2; the 3-node forwarding BDD is 2d-4.* It is lost on every restart. *2026-12-20:* it is also unbounded: `AuditLog::append` pushes onto a per-shard `Vec` and nothing trims it, so every recorded refusal (cross-tenant, workflow_ref, upload_id, stream cap) retains roughly 300 bytes until restart. A tenant holding one valid certificate can drive that growth. | (A): `𝒜` must satisfy (D) | `runtime.rs:1454`, logged as "audit log: in-memory"; `kiseki-audit/src/store.rs:182` |
| 5 | **The key manager is bootstrapped with a fixed key**, per node, not Raft-backed | (N) via Ax-C / `I-K7` if the key is a constant; (D) via G16 | `runtime.rs:3234-3238` (comment: "Current key manager is bootstrapped with a fixed key; production requires the Raft-backed OpenRaftKeyStore"). **The key's value was not traced** — confirm whether it is a constant before rating |
| 6 | **Crypto-shred has no production caller.** *Fixed: `ShredTenantKeys` ships since 2026-12-26 (#363), and asks for retention holds first since 2026-12-29 (ADR-010).* | (N)'s shred line; C2 | `shred_tenant` and `check_shred_allowed` (`kiseki-crypto/src/shred.rs:21`, `:56`) are called only from that file's tests |
| 7 | **Certificate revocation is not applied.** `KISEKI_CRL_PATH` is parsed and ignored | (N): a revoked principal keeps access | `server_config_with_crl` has no caller outside its own module (only test comments mention it). **Partly fixed 2026-12-16 (GH #339):** the S3, NFS, pNFS DS and fabric TCP-framed listeners now apply the CRL, and an unreadable CRL stops the node; the data-path and advisory gRPC listeners followed the same day; the keyserver's gRPC listener still does not |
| 8 | **Backups capture no shards** on either path | not a clause — operator expectation; Π | `admin_grpc.rs:62` `EmptyShardProvider`; `web/admin_extra.rs:3308` `create_snapshot(&[])` |
| 9 | **The runtime integrity monitor is unwired.** *Fixed 2027-01-02: built anew, see the amendment of ADR-018.* | Π (`I-O7`) | `check_integrity`, `disable_core_dumps`, `lock_memory_pages` have no caller outside `integrity.rs` and acceptance steps |
| 10 | **ControlService admin check is bypassable.** *Fixed 2026-12-18: `extract_role` reads only the role that the server put into the request.* `extract_role` trusts the caller-supplied metadata key `x-kiseki-role` and, when it is absent, returns `ClusterAdmin` ("dev mode, assume admin"). Nothing sets the key from the certificate, though the doc comment says an interceptor does. ControlService is served on the data-path port | (N), and `I-T4` (cluster-admin access requires tenant approval) | `kiseki-control/src/grpc/authz.rs:39-55`; no other occurrence of `x-kiseki-role` in `crates/`; mounted at `runtime.rs:3276` |
| 11 | **Fixed 2026-12-26: it sends the token in `KISEKI_ADMIN_TOKEN`.** Before: **`kiseki-admin` cannot authenticate.** It sends no `Authorization` header and reads no token, while every route it calls requires one (401 without a header, 503 if `KISEKI_ADMIN_TOKEN` is unset). The operator CLI works only with `KISEKI_ADMIN_AUTH_DISABLED=true` — which is how operators are pushed to open the admin tier | (N) once auth is disabled to make the CLI work | `kiseki_admin.rs:97-140` send no header (the only matches for `authorization` are an error comment at `:54` and tests at `:2844`, `:2851`); gate at `web/auth.rs:195-215` |
| 12 | **StorageAdminService had no authorization check** (found 2026-12-17). It was served on the data-path port with no interceptor, so any certificate the cluster CA signed, a tenant's included, could drain nodes, split shards or change tuning; ADR-025 restricts it to admin-OU certificates. **Fixed 2026-12-17 when TLS is configured** (`storage_admin::admin_interceptor`); without TLS there is no check. SRE roles unbuilt (D29f) | (N), `I-T4` | `runtime.rs` router (`add_service(storage_admin_svc)`, no layer) |

### Note on #2

The #50 fix (avoid a flush per `fio --direct=1` COMMIT) is a performance
fix. A (D)-conformant version must reply `UNSTABLE` from WRITE and make
COMMIT durable, as NFSv3 does. It cannot keep `FILE_SYNC` while
buffering. `docs/operate/durability.md:410` additionally claims NFS
COMMIT reaches `gateway.fsync_pending()`; its only call site is
`native/server.rs:956`.

## 2. Reported by the auditors, not re-verified here

| Defect | Clause | Auditor's evidence |
|---|---|---|
| NFSv4 SETATTR replies OK and applies nothing (chmod, chown, truncate). *Truncate fixed 2026-12-23* *Mode, owner and group: built with ADR-059. Times are still dropped with an OK (read 2027-01-02); `docs/clients/nfs.md` says so* | (D)/(R) | `nfs4_server.rs:2275-2305` |
| NFSv4 LOCKU/LOCKT return `NFS4ERR_OP_ILLEGAL` — a lock can be taken, never released. **Built 2026-12-28** (ADR-059 step 8b) | (P) | `nfs4_server.rs:436-489` |
| The FUSE client ships plaintext over a plaintext native transport; client-side encryption (`domain-model.md` §6) is unbuilt. Two auditors independently. *The transport: fixed 2026-12-26, the mount takes a certificate (ADR-042 §2.2). Client-side encryption is still unbuilt* | (N) against the A-E4 network observer | `kiseki_client.rs:394`; `remote_http.rs:31-34` |
| Remote `fsync_pending` is the trait default `Ok(())`; no override in `native_remote.rs`, `remote_http.rs` or `remote_nfs/v4.rs` (re-verified by the admin auditor; the only override is `mem_gateway.rs:1689`) *Nobody calls it there (read 2027-01-02): the mount over the native protocol has its own `fsync`, and the NFS client of Kiseki asks for each write to be on disk* | (R)'s POSIX floor; (D) | `kiseki-gateway/src/ops.rs:257-259` |
| NFSv3 COMMIT flushes the gateway write buffer but never calls `fsync_pending()`, so neither NFS version drains the group-commit windows on fsync. Two auditors independently. *Fixed 2026-12-23 for both versions; the pNFS data server not checked* *(read 2027-01-02: it takes no writes)* | (D), (R)'s POSIX floor | `nfs3_server.rs:999-1008`; the only production `fsync_pending()` caller is `native/server.rs:956` |
| No shipped client calls the native `GatewayDataService` `Fsync` RPC, so that one production fsync path has no caller. *Fixed (read 2027-01-02): the FUSE mount does* | (D) | found while editing `docs/guide`; not traced |
| NFSv3 SETATTR applies mode only; chown, truncate and utimes are dropped with an OK reply. *Truncate fixed 2026-12-23* *Another owner is refused, and times are still dropped with an OK (read 2027-01-02)* | (D)/(R) | `nfs3_server.rs:585-627` |
| `/ui/api/ops/{maintenance,backup,scrub}` log an event and return ok. Two auditors independently. *Maintenance fixed 2026-12-31:* the endpoint is gone, and `kiseki-admin maintenance` sets it on every node (ADR-025) | operator safety; maintenance does not freeze writes | `web/api.rs:471-504` |
| Device evacuation records progress and moves no data; SMART auto-evacuation has no caller *Evacuation moves the data since ADR-050 (rev 3). Nothing reads SMART, so nothing evacuates by itself (read 2027-01-02)* | (D) once a device is removed | `storage_admin.rs:668-711`; `kiseki-chunk/src/device.rs:180` |
| Every `TenantKmsProvider`, `InternalProvider` included, is constructed only in tests; KMIP/PKCS#11 do not exist. *2027-01-01: `InternalProvider` wraps what the tenant key group keeps, and a tenant can have a key of its own in a Vault (ADR-028 rev 3); the clients that nothing called are gone* | — | provider `::new` call sites |
| NFS can silently drop TLS: the TLS config is built with `.ok()?` after the posture gate has passed on `cfg.tls.is_some()`, so an unreadable bundle yields `nfs_tls = None`. What `nfs_server` then does was **not traced**. *Fixed (read 2027-01-02): the server does not start* | (N) | `runtime.rs:2823`, `:2872-2881` |
| No RPCSEC_GSS (Kerberos) *Built with ADR-059* | — | `kiseki-gateway/tests/rpcsec_gss.rs:6-11` |
| Capacity and Raft metrics registered but never updated, so the documented alerts cannot fire *Still so (read 2027-01-02). `docs/operate/monitoring.md` names them, and no alert in it uses one* | Π | per-field grep of `ServerMetrics` |
| `kiseki-client cache --wipe` wipes a fresh empty pool, never existing ones. *Fixed 2026-12-31:* the option is gone; a mount wipes its own pool, and `cache --scrub` removes what killed mounts left (ADR-031 §12) | (N) via `I-CC12` if relied on | `kiseki_client.rs:646-675` |
| `cluster_max_files` estimator sums across nodes with no replication divisor: overstates N× under RF=N. *Fixed 2027-01-02:* it is that of the node with the least room, since every node has the metadata of all files | Π | `web/admin_extra.rs:1731` |
| `KISEKI_CHUNK_FLUSH_INTERVAL_MS=0` reaches `tokio::time::interval(0)`, which panics. *Fixed 2027-01-02: 0 counts as 1* | (P) | `runtime.rs:1332-1338` (not run) |

## 3. Already tracked elsewhere (not duplicated)

- Retention holds do not block GC (`I-C2b`) — `2026-12-11-proven-rules-not-enforced.md` B2; ADR-051 accepted, unbuilt.
- `RemoveDevice` deletes a device holding live chunks (`I-D5`) — same file, B1; ADR-050 accepted, unbuilt.
- Learners promoted with no catch-up gate (`I-SF3`) — same file, B4.
- Gateway decrypt cache not wiped after shred — `2026-12-13-comments-that-claim-wiring-that-does-not-exist.md` §1 (ADR-057 R4).
- Shipped pruning violates amended `I-L4` — `2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md`.
- Tier data on the container's writable layer — `2026-12-12-adr049-tier-resolver-picks-unusable-mounts.md`; ADR-049 rev 7.
- `KISEKI_RAFT_FLUSH_INTERVAL_MS` inert on multi-node — `2026-12-14-raft-flush-interval-is-inert-in-multi-node.md`.
- RF=N: aggregate throughput independent of node count — `2026-12-13-cluster-idle-under-full-load-rf-n.md`.

## Asks

1. **Architect:** confirm #1–#7 and #10 as violations of the clauses named, and
   order them against the open enforcement work. #1, #2, #3 and #10 are each
   reachable by an unauthenticated network peer or an ordinary crash.
2. **Implementer:** confirm #5's key value; re-verify §2 before acting.
3. **Until fixed**, the docs carry warnings: do not expose the S3 port or
   the Raft ports to untrusted networks; NFSv4 data is durable only after
   CLOSE; audit records do not survive a restart; backups capture nothing.
