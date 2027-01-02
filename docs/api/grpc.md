# gRPC Services

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Service definitions live in `specs/architecture/proto/kiseki/v1/*.proto`.
Code is generated into the `kiseki-proto` crate. This page lists every
service in those files and says whether `kiseki-server` actually serves
it (`crates/kiseki-server/src/runtime.rs`).

## Listeners

| Port (default) | Env var | What is served |
|---|---|---|
| 9100 | `KISEKI_DATA_ADDR` | Data-path gRPC: `ControlService`, `KeyManagerService`, `LogService`, `AdminService`, `StorageAdminService`, `ClusterChunkService`, and `GatewayDataService` when the native binding selector plans its gRPC binding |
| 9101 | `KISEKI_ADVISORY_ADDR` | `WorkflowAdvisoryService` (isolated runtime, ADR-021) |
| 9102 | `KISEKI_ADVISORY_STREAM_ADDR` | Advisory stream listener |
| 9103 | — | Native TCP-framed binding of `GatewayDataService` (ADR-042 §2.2; postcard-framed, not gRPC) |
| data port + 50 (9150) | — | Inter-node fabric TCP-framed listener for chunk fragments (same handler as `ClusterChunkService`) |

| Service | Proto | Served by `kiseki-server`? |
|---|---|---|
| `LogService` | `log.proto` | Yes, 9100 |
| `KeyManagerService` | `key.proto` | Yes, 9100 |
| `TenantKeyService` | `key.proto` | **No** — defined, not registered |
| `ControlService` | `control.proto` | Yes, 9100 |
| `AdminService` | `admin.proto` | Yes, 9100 |
| `StorageAdminService` | `storage_admin.proto` | Yes, 9100 |
| `ClusterChunkService` | `cluster_chunks.proto` | Yes, 9100 |
| `GatewayDataService` (`kiseki.v1.native`) | `gateway_data.proto` | Yes, gRPC on 9100 and TCP-framed on 9103 |
| `WorkflowAdvisoryService` | `advisory.proto` | Yes, 9101 |
| `AuditExportService` | `audit.proto` | **No** — defined, not registered |

---

## LogService

**Port**: 9100 · **Provider**: `kiseki-log` via `kiseki-server`

| RPC | Description (from `log.proto`) |
|---|---|
| `AppendDelta` | Append a delta to a shard. Returns the assigned sequence number. |
| `AppendChunkAndDelta` | Append a delta and its new `cluster_chunk_state` rows atomically. A follower gateway that hits `ForwardToLeader` re-issues the append here against the shard leader. |
| `ReadDeltas` | Read deltas in `[from, to]` inclusive from a shard. |
| `ShardHealth` | Shard health and metadata. |
| `SetMaintenance` | Set or clear maintenance mode on a shard (I-O6). Recorded in the audit log first; refused if it cannot be (I-A7). |
| `DecrementChunkRefcount` | Decrement a chunk's replicated refcount on the shard leader (forward half of the delete path, I-C2). |

Log truncation/GC, shard split and compaction are not `LogService` RPCs.
Split and merge are exposed through `StorageAdminService`
(`SplitShard`, `MergeShards`).

---

## KeyManagerService

**Port**: 9100, served in-process by `kiseki-server` · **Provider**: `kiseki-keymanager`

| RPC | Description (from `key.proto`) |
|---|---|
| `FetchMasterKey` | Fetch the master key for an epoch. Called at server startup and on rotation. Only the leader of the keyservers answers. |
| `CurrentEpoch` | Current epoch, retained epochs, and the key group's deployment profile (D26c-ii; empty if not reported). Also which epochs are being retired. |
| `RotateSystemKey` | Rotate the system key; creates a new epoch. On the keyserver, for a cluster admin (`OU=admin`) who gives a reason; recorded in the audit log first (I-A7); a storage node's own `KeyManagerService` refuses it. |
| `RetireSystemKeys` | Have the storage nodes seal again what is sealed under an epoch or an earlier one. Destroys no key. As `RotateSystemKey`: on the keyserver, for a cluster admin who gives a reason, and recorded first. |
| `CancelRetirement` | Take that back, by its id. The same. |
| `DestroySystemKeys` | Destroy the epochs of a retirement that is through, for good. As `RotateSystemKey`; and every storage node has to say itself that it needs none of them. |
| `Health` | Health check. |

The key manager never sees individual chunk IDs (ADR-003). System DEK
derivation is local (HKDF, no RPC).

## TenantKeyService (not served)

Defined in `key.proto`, not registered by `kiseki-server`:
`RotateTenantKey`, `CryptoShred`, `FullReEncrypt`, `CheckKmsHealth`.
`kiseki-admin keys shred` calls the keyserver's `TenantKeyStoreService`
instead (see [CLI](cli.md)).

---

## ControlService

**Port**: 9100 (the proto comment says "management network"; in the
shipped server it shares the data-path listener) · **Provider**: `kiseki-control`

| Group | RPCs |
|---|---|
| Organizations | `CreateOrganization`, `ListOrganizations` (for a cluster admin), `GetOrganization` (also for the tenant's own admin), see [`kiseki-admin tenant`](cli.md#tenant) |
| Namespaces | `ListNamespaces` (for the tenant's admin, and with its approval for a cluster admin) |
| Access to what is a tenant's | `RequestAccess` (for a cluster admin), `ApproveAccess`, `DenyAccess` (for the tenant's admin), `ListAccessRequests` (for both), see [`kiseki-admin access`](cli.md#access) |
| Quota | `GetTenantUsage`, `SetQuota` (for the tenant's admin, and with a tenant for a cluster admin), `ListQuotaCeilings` (for a cluster admin, see [`kiseki-admin quota`](cli.md#quota)) |
| Policy | `SetComplianceTags`, `SetRetentionHold`, `ReleaseRetentionHold`, `ListRetentionHolds` |
| Flavor | `ListFlavors`, `MatchFlavor` |
| Federation | `RegisterPeer`, `ListPeers` |
| Maintenance | `SetMaintenanceMode` |
| Read pins | `GetLongestReadPin`, `SetLongestReadPin` (for the tenant's admin, see [`kiseki-admin read-pins`](cli.md#read-pins)) |
| Kept shards | `GetKeptShards`, `KeepShards` (for the tenant's admin, see [`kiseki-admin shards keep`](cli.md#shards--forwarding)) |
| First shards | `GetShardBounds`, `SetShardBounds` (for a cluster admin), `MakeBucket` (for the tenant's admin, see [`kiseki-admin bucket make`](cli.md#shards--forwarding)) |
| Compression | `GetCompression`, `SetCompression` (for the tenant's admin, see [`kiseki-admin compression`](cli.md#compression)) |
| Advisory service | `GetAdvisoryPolicy`, `SetAdvisoryState`, `SetAdvisoryLimits`, `SetAdvisoryBounds` (for the tenant's admin, and with `cluster` for a cluster admin, see [`kiseki-admin advisory`](cli.md#advisory)) |
| Client cache | `GetCachePolicy`, `SetCachePolicy` (for the tenant's admin, and with `cluster` for a cluster admin, see [`kiseki-admin cache`](cli.md#cache)) |
| S3 access keys | `CreateAccessKey`, `ListAccessKeys`, `RevokeAccessKey` |

`SetComplianceTags` returns `UNIMPLEMENTED` (2026-12-21). It used to
answer OK and store nothing. So does `SetQuota` in a cluster of one node. An organization that is created with
a quota or a dedup policy is refused the same way: set its quota with `SetQuota`. Compliance
tags can be set only when an organization is created. No RPC sets a
namespace's tags. `CreateProject` and `CreateWorkload` return `UNIMPLEMENTED`: nothing that a client sends names one.

An organization is a record that the whole cluster keeps (ADR-025). A tenant needs none: its certificate says who it is.
`CreateOrganization` goes to the node that leads the control plane; the others return `FAILED_PRECONDITION`. A name that is taken is
`ALREADY_EXISTS`. Any node answers the three that read, with all that was committed when it was asked, or `UNAVAILABLE`.
`ListNamespaces` has 10,000 at once; `more` says that there are others after the last id. To a cluster admin it gives no names, and it is
recorded in the tenant's audit trail before it is answered. A server without a control plane returns `FAILED_PRECONDITION` for all four.

Every RPC above that changes something is recorded in the audit log first, and refused if it cannot be (I-A7). A caller
has one such change in progress at a time on a node. Its next one waits, and
is refused after 10 seconds. A change that has not answered in 20 seconds
returns `DEADLINE_EXCEEDED` and may still take effect.

`RequestAccess` stores the level and duration asked for; unstated means
read-only for 24 hours, and the longest window is 720 hours. An approval holds
on every node and past a restart. `ListNamespaces` takes it from the admin who asked and from nobody else. The certificate says who asks and who answers; over TLS
`requester_id`, `approved_by` and `denied_by` decide nothing. Giving the same answer twice is safe. A request of another tenant is answered
as one that does not exist.
`tenant_id` must be a tenant's id, and an `org`
scope must name the same tenant. `SetMaintenanceMode` applies to every
namespace and refuses a `shard_id` scope.

The access key RPCs are for the tenant's own admin (a certificate with the
tenant's SAN and `OU=tenant-admin`), whose certificate says which tenant; a
cluster admin is refused with `PERMISSION_DENIED`. Only the node that leads the
control plane answers; the others return `FAILED_PRECONDITION`.
`CreateAccessKey` returns the secret once. If it fails in any other way, a key
may have been recorded whose secret nobody has: list the keys, and revoke it.
Over TLS S3 takes such a key or a tenant's certificate
([ADR-058](../decisions/adr/058-s3-access-keys.md)).

`GetRecordPipeline`, `FetchOperationRecords` and `ConfirmOperationRecords` also take the certificate of the
tenant's audit receiver (`OU=audit-receiver`), which is refused everywhere else. `SetRecordPipeline` is for
the tenant's own admin. A cluster admin names the tenant in `tenant_id`, and can turn its pipeline off once
the tenant's key is destroyed and nothing was confirmed for 7 days; before that the answer is `FAILED_PRECONDITION`.

`ListUnnamedObjects`, `NameUnnamedObject` and `RemoveUnnamedObject` are for the
tenant's own admin too. They are about the objects that no name leads to
([ADR-059](../decisions/adr/059-identities-and-rights-inside-a-tenant.md) D1; see
[`kiseki-admin unnamed`](cli.md#unnamed)). Any storage node answers them. A list
has at most 1000 objects; `more` says that there are others after the last id.

Apart from `RevokeAccessKey` and `RemoveUnnamedObject` there are no delete RPCs, and
there are no advisory-policy RPCs, in `ControlService`.

---

## WorkflowAdvisoryService

**Port**: 9101 (separate listener) · **Provider**: `kiseki-advisory` via `kiseki-server`, isolated tokio runtime

| RPC | Type | Description |
|---|---|---|
| `DeclareWorkflow` | Unary | Declare a workflow with a profile and an initial phase. It lives for `ttl_seconds`: an hour if that is 0, and 86,400 at most. Returns a `WorkflowRef` handle. |
| `EndWorkflow` | Unary | End a workflow before its time. |
| `PhaseAdvance` | Unary | Advance to the next phase. Phase order is monotonic (I-WA13). |
| `GetWorkflowStatus` | Unary | The current phase. |
| `AdvisoryStream` | Bidirectional streaming | Hints in, one answer for each. The first message names the workflow, and every one after it has to name the same one. |
| `SubscribeTelemetry` | Server streaming | What the tenant uses itself, once a second (see below). |

**Who has a workflow.** The tenant of the certificate that declared it (ADR-021 §12). For everybody
else it is `NOT_FOUND`, with the same words as one that does not exist, and so is one whose time is
over. Declarations, ends, advances, subscriptions and calls about a workflow that the caller does not
have are in the tenant's audit log. A call that cannot be recorded is not done (`UNAVAILABLE`).

**Limits.** Each tenant has its own on each node, and gets `RESOURCE_EXHAUSTED` above them:

| What | Limit |
|---|---|
| calls that are recorded | 10 a second, 20 at once |
| calls about a workflow that the tenant does not have, and refused advances | 1 a second, 10 at once |
| hints, over this service and the TCP stream together | 100 a second |
| workflows | 10 at once, 10 declared a second |
| subscriptions | 4 at once |
| streams of hints, over this service and the TCP stream together | 64 at once |

All tenants of a node together can have 200 calls recorded a second. Above that the answer is
`RESOURCE_EXHAUSTED` too.

**Telemetry.** A subscription names one or both of two channels; others are `UNIMPLEMENTED`. Each sends
one event of 128 bytes a second. It says how much of its share of the
[memory for unstored writes](../admin/configuration.md#memory-for-unstored-writes) the tenant holds on
this node, and nothing about other tenants or how busy the node is:

| The tenant holds | `BACKPRESSURE` | `QOS_HEADROOM` |
|---|---|---|
| less than half | ok, retry after < 50 ms | ample |
| from half | ok, retry after < 50 ms | moderate |
| from three quarters | soft, 250–1000 ms | tight |
| from 95 % | hard, 1–10 s | exhausted |

A client needs a certificate that names its tenant: without TLS there is no telemetry.

### Advisory stream message types

**Inbound hints** (client to storage):

- Access pattern declaration
- Prefetch range (up to 4096 tuples per hint, I-WA16)
- Affinity pool preference (via opaque pool handles, I-WA19)
- Priority class (within policy-allowed maximum)
- Retention intent
- Dedup intent
- Collective checkpoint announcement
- Deadline hint

A hint is counted and answered. No storage decision uses one yet.

---

## StorageAdminService (ADR-025)

**Port**: that of `KISEKI_MGMT_ADDR`, or without it 9100, the data-path
listener (`KISEKI_DATA_ADDR`).
**Provider**: `kiseki-server`
**Consumers**: cluster admin via the `kiseki-admin` CLI; programmatic admin tooling
**Status**: 49 RPCs defined in `storage_admin.proto`, served by `kiseki-server`. Five are not built and answer `UNIMPLEMENTED` with the reason: `AddDevice`, `SetPoolThresholds`, `RebalancePool`, `DeviceHealth` and `IOStats`. The table has the main ones

| RPC | Type | Description |
|---|---|---|
| `TenantRetention` | Unary | For a keyserver's certificate only: which of a tenant's namespaces have to be retained and are under a hold. A shred asks it first (ADR-010) |
| `SystemKeysLeft` | Unary | For a keyserver's certificate only: the nodes that this node knows of, and its own last count of what it has under the system keys that are being retired. `DestroySystemKeys` asks each node (ADR-003) |
| `ClusterStatus` | Unary | Cluster-wide status summary (node/shard/pool counts, total/used capacity, leader) |
| `ListDevices` / `GetDevice` | Unary | The data devices of the node that is asked; `GetDevice` counts what is on it |
| `AddDevice` | Unary | `UNIMPLEMENTED`: a node gets its devices by `KISEKI_RAW_DEVICES` |
| `RemoveDevice` | Unary | Whether a device may be taken out, and which disk it is. Refused unless it was evacuated and nothing is on it (I-D5) |
| `EvacuateDevice` / `CancelEvacuation` | Unary | Move all that is on a device to the others of the node, or stop that |
| `ListPools` / `GetPool` / `PoolStatus` | Unary | Query affinity pools (PoolStatus also returns capacity_state ∈ ok/warning/critical/readonly, from 70, 85 and 95 %; nothing acts on it) |
| `CreatePool` / `SetPoolDurability` | Unary | Pool lifecycle (durability change rejected when pool is non-empty) |
| `SetPoolThresholds` | Unary | `UNIMPLEMENTED`: nothing acts on thresholds |
| `RebalancePool` | Unary | `UNIMPLEMENTED`: use `EvacuateDevice` to move data off a device |
| `ListShards` / `GetShard` | Unary | Query shard state (members, leader, last_applied) |
| `SplitShard` | Unary | Shard split per ADR-033 |
| `MergeShards` | Unary | Merges two adjacent shards, named in either order (ADR-034 §2a). The upper one takes the keys of both and is the answer; the lower one stays listed with an empty range. Refused if it would leave fewer than 1.5 shards per node (I-L11), or without a control plane |
| `GetSplitsByItself` / `SetSplitsByItself` | Unary | Whether shards are split and merged by themselves, and from when on they are split (ADR-033 §3b). Only a cluster admin sets it |
| `SetMergesByItself` | Unary | When two shards are merged by themselves (ADR-034 §4a). `GetSplitsByItself` shows it |
| `DrainNode` / `CancelDrain` | Unary | Take a node out for good, or keep it after all (ADR-035 §5). For the leader of the control plane, from a cluster admin. Refused if too few nodes would be left (I-N4). `GET /admin/drains` shows how it stands |
| `SetShardMaintenance` | Unary | One shard takes no new writes until it is turned off (I-O6; ADR-025). For the leader of the control plane; `ControlService.SetMaintenanceMode` is for the whole cluster |
| `GetMaintenanceMode` | Unary | What is in maintenance, and what each node says of it. Any node answers |
| `GetTuningParams` / `SetTuningParams` | Unary | 8 parameters of the node that is asked, stored there. Only `rebalance_rate_mb_s` can be changed; a change of another one is `UNIMPLEMENTED`, as nothing reads it |
| `TriggerScrub` / `RepairChunk` / `ListRepairs` | Unary | On-demand integrity ops + history ring (4096 records) |
| `DeviceHealth` | Server streaming | `UNIMPLEMENTED`: use `ListDevices` |
| `IOStats` | Server streaming | `UNIMPLEMENTED`: use `/metrics` of each node |

**Observability**: every RPC emits `StorageAdminService.<RpcName>` OTEL span and bumps `kiseki_storage_admin_calls_total{rpc, outcome}` (outcome ∈ ok / client_error / server_error / unimplemented).

**Cluster scope**: device and pool mutations are *node-local* today:
responses carry `committed_at_log_index = 0`. Raft replication of these
mutations through the cluster control shard is a follow-up documented in
`specs/implementation/adr-025-storage-admin-api.md`.

---

## Other services

- **AdminService** (`admin.proto`, served on 9100): `CreateSnapshot`,
  `RestoreSnapshot`, `ListSnapshots`. All three answer `UNIMPLEMENTED`:
  there is [no backup](../admin/backup-recovery.md) yet.
- **ClusterChunkService** (`cluster_chunks.proto`, served on 9100):
  node-to-node fragment RPCs `PutFragment`, `GetFragment`,
  `DeleteFragment`, `HasFragment`, `Reseal`. When a TLS bundle is configured the
  server wraps it with a SAN check.
- **GatewayDataService** (`gateway_data.proto`, package
  `kiseki.v1.native`, ADR-042): the native client data path. Covers
  object ops (`PutObject`, `GetObject`, streams, multipart), [read pins](#read-pins), POSIX-style
  ops (`PathLookup`, `Getattr`, `Access`, `Setattr`, `ReadDir`, `Create`, `Mkdir`,
  `Symlink`, `Readlink`, `Unlink`, `Rmdir`, `RenameWithinShard`, `Read`,
  `Write`, `Fsync`; an error's message is the name of an errno), [`ReadVersion` and `GetCachePolicy`](#keeping-what-was-read),
  [leases](#leases-on-files), `ReadSealed` (an object sealed, with the keys
  of its pieces: [only where both admins allow it](../security/model.md#native-client-encryption)), and `GetTopology`.
- **AuditExportService** (`audit.proto`, **not served**):
  `StreamTenantAudit`, `GetAuditConfig`, `SetAuditConfig`.

### Keeping what was read

For a client that keeps content on a disk of its own ([ADR-031 §12](../decisions/adr/031-client-side-cache.md)).

| RPC | What it does |
|---|---|
| `ReadVersion` | A range of a file with the version that it is of, a SHA-256 of the bytes, and whether they may be kept. If `version` is set and the file has another one, the answer has no bytes |
| `GetCachePolicy` | What the cluster's admin and the tenant's allow together, whether content of the namespace may be kept, and 16 bytes (`whose`) that stand for the requester, so that nobody is served from another one's cache |

- With `strict`, the answer has every write that was finished before, and what was written to the file at this node is stored
  first. Without it only the version can be asked for (`length` 0), and the answer may be some seconds old.
- No `version` in the answer means that something was written to the file and is not stored. Do not keep the bytes.
- `may_keep`: `NO` where HIPAA applies or reads are recorded, or a policy says so. Drop what you have of the namespace.
  Unspecified means that the node cannot tell now: keep nothing new.
- A single `ReadVersion` has at most 8 MiB.
- `GetCachePolicy` answers `UNAVAILABLE` if the node cannot tell.

### Read pins

A read pin keeps a namespace readable as it was when the pin was made, for a while, whatever is written, replaced or
deleted meanwhile ([ADR-060](../decisions/adr/060-read-pins.md)). It is for a client that reads many objects and needs
them to be of one time. Only the native API has them.

| RPC | What it does |
|---|---|
| `MakeReadPin` | Makes a pin of a namespace, for `ttl_ms` (default 60 seconds, at most 5 minutes or what the tenant's admin has set). Answers its id and how long it holds |
| `GetObjectByPin`, `HeadObjectByPin` | An object by name or by id, as the pin has it |
| `ListObjectsByPin` | The names, as the pin has them |
| `ReleaseReadPin` | Ends it before its time. One that is over already is no error |

- Everything that was acknowledged before `MakeReadPin` was called is in the pin. In a namespace with several shards, writes
  that were made at the same time as the pin may be in it or not, each for itself.
- A pin cannot be prolonged. Make another one, which has a later state.
- A pin gives nobody a right. The list and the policy of the namespace count as they are now: a change of them ends the
  use of older pins (`UNAVAILABLE`), and another pin has it. The lists of directories and objects count as they were when the pin was made. So if you
  close a directory, who could read there before can still do so by an older pin, for 5 minutes at most. To end that at once, set
  `kiseki-admin read-pins longest <bucket> none`.
- Release a pin that you do not need any more: while it is there, the log and the content of what was deleted stay.
- A namespace with a HIPAA tag takes no pins, because its reads may not be old.

| Status | Meaning |
|---|---|
| `FAILED_PRECONDITION` | The pin is over, or the namespace takes none |
| `UNAVAILABLE` | This node cannot answer by the pin, for instance because it has started since. Ask another node, and if none can, make another pin |
| `RESOURCE_EXHAUSTED` | A shard has too many pins (1024, and a tenant as many as are still free) |
| `INVALID_ARGUMENT` | `ttl_ms` is 0 |
| `UNIMPLEMENTED` | A server of one node has none |

### Leases on files

A client that reads a file, changes it and writes it back can take a lease on it first
([ADR-042 §9.1](../decisions/adr/042-native-gateway-data-service.md)). Nobody else gets one meanwhile, at any node. If the client is cut off
until its lease is over and somebody else has one, what it sends or stores later is refused, so it does not overwrite what they wrote.

| RPC | What it does |
|---|---|
| `AcquireLease` | Takes the lease of a file, for `requested_ttl_ms` (0: 30 seconds; at most 5 minutes). Others get it 5 to 10 seconds after that. Answers the lease's id, its fencing token and how long it lasts, or `held` with the time that is left, without saying who has it |
| `RenewFileLease` | The time begins again. The token stays. Do it after a third of the time |
| `ReleaseFileLease` | Gives it back |
| `UnderLease` | One `Write`, `Fsync`, `Setattr` of the size, `Create` that truncates, `Unlink` or `RenameWithinShard` (the lease of the renamed file comes first), done only if the id and token that it names are those of the file's lease |

- **A lease is advisory.** It keeps apart the clients that take one. A write that names none is taken as ever: over S3, NFS, a mount, or a native
  verb outside of `UnderLease`. If one of these changed the file since the holder wrote to it, the holder's `Fsync` is refused (`ECHANGED`) instead of
  mixing both.
- A write is safe when its `Fsync` was answered with OK, under the same lease. An `Fsync` outside of `UnderLease` says nothing about what was written
  under a lease, even if it is answered with OK. After a refusal, take a new lease and read the file again.
- To get or renew a lease takes the right to write to the file. A shard has room for 65,536 leases, and one identity for 1,024 of them.
- The audit log has the token of each request that was made under a lease (`fencing_token`, or `fencing=` in `kiseki-admin operation-records read`).
- **Upgrade all nodes before the first client takes a lease.** A node of an older version cannot read what a lease writes to the log.
- `RenewLease` and `ReleaseLease`, which name no file, are answered with `UNIMPLEMENTED`.

| Status | Meaning |
|---|---|
| `ABORTED`, `EFENCED current=<token> taken=<yes\|no\|unknown>` | The lease is not that of the file any more. Nothing was changed now. `taken` says whether the same request was done earlier. For an `Fsync` it is never `no`: the server may have stored a part of the data already |
| `ABORTED`, `ECHANGED` | Somebody without a lease changed the file since the holder wrote to it |
| `NOT_FOUND` | There is no such lease of yours |
| `FAILED_PRECONDITION`, `EISDIR` | It is a directory |
| `INVALID_ARGUMENT` | The change cannot be made under a lease, or not under these |
| `RESOURCE_EXHAUSTED` | There are too many leases |
| `UNIMPLEMENTED` | A server of one node has none |

## Discovery

There is no `DiscoveryService` proto. It is listed in
`specs/architecture/api-contracts.md` and is specified, not built
(ADR-008). What ships for native-client discovery:

- `GatewayDataService.GetTopology` (gRPC on 9100, TCP-framed on 9103).
- The HTTP endpoints `GET /cluster/info` and
  `GET /cluster/shards/{shard_id}/leader` on the metrics port (9090); see
  [REST API](rest.md).

---

## Protocol binding

- **Protobuf definitions**: `specs/architecture/proto/kiseki/v1/*.proto`
- **Generated code**: `kiseki-proto` crate
- **Workflow ref header**: `x-kiseki-workflow-ref-bin` (16 raw bytes as
  gRPC binary metadata, not a proto field, per ADR-021)
