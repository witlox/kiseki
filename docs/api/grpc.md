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
| `FetchMasterKey` | Fetch the master key for an epoch. Called at server startup and on rotation. |
| `CurrentEpoch` | Current epoch, retained epochs, and the key group's deployment profile (D26c-ii; empty if not reported). |
| `RotateSystemKey` | Rotate the system key; creates a new epoch. On the keyserver, for a cluster admin (`OU=admin`) who gives a reason; recorded in the audit log first (I-A7); a storage node's own `KeyManagerService` refuses it. |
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
| Tenant lifecycle | `CreateOrganization`, `CreateProject`, `CreateWorkload`, `GetOrganization`, `ListOrganizations` |
| Namespace | `CreateNamespace` |
| IAM | `RequestAccess`, `ApproveAccess`, `DenyAccess` |
| Policy | `SetQuota`, `SetComplianceTags`, `SetRetentionHold`, `ReleaseRetentionHold` |
| Flavor | `ListFlavors`, `MatchFlavor` |
| Federation | `RegisterPeer`, `ListPeers` |
| Maintenance | `SetMaintenanceMode` |
| Read pins | `GetLongestReadPin`, `SetLongestReadPin` (for the tenant's admin, see [`kiseki-admin read-pins`](cli.md#read-pins)) |
| S3 access keys | `CreateAccessKey`, `ListAccessKeys`, `RevokeAccessKey` |

`SetQuota` and `SetComplianceTags` return `UNIMPLEMENTED` (2026-12-21).
They used to answer OK and store nothing. Quotas can be set only when an
organization, project or workload is created. Compliance tags can be set
only when an organization or project is created. No RPC sets a
namespace's tags.

Every RPC above that changes something is recorded in the audit log first, and refused if it cannot be (I-A7). A caller
has one such change in progress at a time on a node. Its next one waits, and
is refused after 10 seconds. A change that has not answered in 20 seconds
returns `DEADLINE_EXCEEDED` and may still take effect.

`RequestAccess` stores the level and duration asked for; unstated means
read-only for 24 hours, and the longest window is 720 hours. An approval holds
on every node and past a restart. Giving the same answer twice is safe.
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
| `DeclareWorkflow` | Unary | Declare a new workflow with profile, initial phase, and TTL. Returns a `WorkflowRef` handle and authorized pool handles. |
| `EndWorkflow` | Unary | End a declared workflow. Triggers audit summary and GC of workflow state. |
| `PhaseAdvance` | Unary | Advance to the next phase. Phase order is monotonic (I-WA13). |
| `GetWorkflowStatus` | Unary | Query current workflow state, phase, and budget usage. |
| `AdvisoryStream` | Bidirectional streaming | Multiplexed channel: hints in (client to storage), telemetry out (storage to client). |
| `SubscribeTelemetry` | Server streaming | Subscribe to specific telemetry channels for a workflow. |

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

**Outbound telemetry** (storage to client):

- Backpressure signal (ok / soft / hard severity with retry-after)
- Placement locality class (local-node / local-rack / same-pool / remote / degraded)
- Materialization lag
- Prefetch effectiveness
- QoS headroom
- Hotspot detection (caller-owned compositions only)

---

## StorageAdminService (ADR-025)

**Port**: 9100, the data-path listener (`KISEKI_DATA_ADDR`). The
`kiseki-storage` CLI defaults to `http://localhost:50051`, which does
**not** match; pass `--endpoint http://<node>:9100` or set
`KISEKI_STORAGE_ENDPOINT`.
**Provider**: `kiseki-server`
**Consumers**: cluster admin via the `kiseki-storage` CLI; programmatic admin tooling
**Status**: 26 RPCs defined in `storage_admin.proto`, all handled by `kiseki-server`

| RPC | Type | Description |
|---|---|---|
| `ClusterStatus` | Unary | Cluster-wide status summary (node/shard/pool counts, total/used capacity, leader) |
| `ListDevices` / `GetDevice` | Unary | Query storage devices |
| `AddDevice` / `RemoveDevice` | Unary | Add a device to a pool / remove a device from its pool |
| `EvacuateDevice` / `CancelEvacuation` | Unary | Trigger or cancel device evacuation |
| `ListPools` / `GetPool` / `PoolStatus` | Unary | Query affinity pools (PoolStatus also returns capacity_state ∈ ok/warning/critical/readonly) |
| `CreatePool` / `SetPoolDurability` | Unary | Pool lifecycle (durability change rejected when pool is non-empty) |
| `SetPoolThresholds` | Unary | Per-pool capacity thresholds; ADR-024 defaults when unset |
| `RebalancePool` | Unary | Trigger pool rebalance; returns rebalance_id |
| `ListShards` / `GetShard` | Unary | Query shard state (members, leader, last_applied) |
| `SplitShard` | Unary | Shard split per ADR-033 |
| `MergeShards` | Unary | Merges two adjacent shards, named in either order (ADR-034 §2a). The upper one takes the keys of both and is the answer; the lower one stays listed with an empty range. Refused if it would leave fewer than 1.5 shards per node (I-L11), or without a control plane |
| `SetShardMaintenance` | Unary | Per-shard atomic flag — gates writes (`PutFragment` returns `FailedPrecondition`); reads stay served |
| `GetTuningParams` / `SetTuningParams` | Unary | Cluster-wide tuning (8 parameters; persisted to fjall when KISEKI_DATA_DIR is set) |
| `TriggerScrub` / `RepairChunk` / `ListRepairs` | Unary | On-demand integrity ops + history ring (4096 records) |
| `DeviceHealth` | Server streaming | Live device-state-transition events (broadcast(1024)) |
| `IOStats` | Server streaming | Periodic I/O stats samples (broadcast(1024)) |

**Observability**: every RPC emits `StorageAdminService.<RpcName>` OTEL span and bumps `kiseki_storage_admin_calls_total{rpc, outcome}` (outcome ∈ ok / client_error / server_error / unimplemented).

**Cluster scope**: device and pool mutations are *node-local* today:
responses carry `committed_at_log_index = 0`. Raft replication of these
mutations through the cluster control shard is a follow-up documented in
`specs/implementation/adr-025-storage-admin-api.md`.

**Producer wiring**: the `DeviceHealth` and `IOStats` channels exist and
admin clients can subscribe, but no production code publishes to them.
The streams hold open subscriptions and emit nothing.

---

## Other services

- **AdminService** (`admin.proto`, served on 9100): `CreateSnapshot`,
  `RestoreSnapshot`, `ListSnapshots`.
- **ClusterChunkService** (`cluster_chunks.proto`, served on 9100):
  node-to-node fragment RPCs `PutFragment`, `GetFragment`,
  `DeleteFragment`, `HasFragment`. When a TLS bundle is configured the
  server wraps it with a SAN check.
- **GatewayDataService** (`gateway_data.proto`, package
  `kiseki.v1.native`, ADR-042): the native client data path. Covers
  object ops (`PutObject`, `GetObject`, streams, multipart), [read pins](#read-pins), POSIX-style
  ops (`PathLookup`, `Getattr`, `Access`, `Setattr`, `ReadDir`, `Create`, `Mkdir`,
  `Symlink`, `Readlink`, `Unlink`, `Rmdir`, `RenameWithinShard`, `Read`,
  `Write`, `Fsync`; an error's message is the name of an errno),
  leases, `FetchDek` / `BatchFetchDek`, and `GetTopology`.
- **AuditExportService** (`audit.proto`, **not served**):
  `StreamTenantAudit`, `GetAuditConfig`, `SetAuditConfig`.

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
