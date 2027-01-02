# gRPC Services

What a program can call, on which port, and with which certificate. The definitions are in
`specs/architecture/proto/kiseki/v1/*.proto`, and the crate `kiseki-proto` has the code made from them. The comments there say more about each call
than this page.

A program that only reads and writes data has less work with a [mount](../clients/fuse-mount.md) or [S3](../clients/s3.md), and an
operator with [`kiseki-admin`](../reference/cli.md), which calls these services.

## Which service is where

| Service | File | Server | Port | For |
|---|---|---|---|---|
| [`GatewayDataService`](#gatewaydataservice) | `gateway_data.proto` | `kiseki-server` | 9100 (gRPC), 9103 (TCP) | tenants: objects and files |
| [`WorkflowAdvisoryService`](#workflowadvisoryservice) | `advisory.proto` | `kiseki-server` | 9101 | tenants: hints and telemetry |
| [`ControlService`](#controlservice) | `control.proto` | `kiseki-server` | management | tenants' admins and cluster admins |
| [`StorageAdminService`](#storageadminservice) | `storage_admin.proto` | `kiseki-server` | management | cluster admins, on-call |
| `AdminService` | `admin.proto` | `kiseki-server` | management | nobody: its three calls about snapshots answer `UNIMPLEMENTED`. There is [no backup](../operate/backup.md) |
| `LogService`, `ClusterChunkService`, `UploadService` | `log.proto`, `cluster_chunks.proto`, `uploads.proto` | `kiseki-server` | 9100 | the storage nodes among themselves |
| [`KeyManagerService`](#the-keyservers) | `key.proto` | `kiseki-keyserver` | 9400 | storage nodes, cluster admins |
| [`TenantKeyStoreService`](#the-keyservers) | `key.proto` | `kiseki-keyserver` | 9400 | storage nodes, tenants' admins, cluster admins |

| Port | Setting | |
|---|---|---|
| 9100 | `KISEKI_DATA_ADDR` | |
| management | `KISEKI_MGMT_ADDR` | not set: the same as 9100. If it is set, the services marked so are only there |
| 9101 | `KISEKI_ADVISORY_ADDR` | |
| 9102 | `KISEKI_ADVISORY_STREAM_ADDR` | hints over TCP, not gRPC |
| 9103 | `KISEKI_NATIVE_TCP_ADDR`, `disabled` turns it off | the calls of `GatewayDataService` in frames of its own, which is faster |
| 9100 + 50 | | chunks between nodes, not gRPC |

A storage node has a `KeyManagerService` too, on the management port. It is about a store of its own that seals no data; use the
keyservers'.

Over TLS each call checks the certificate: [who may call what](../secure/authentication.md#grpc-role-based-authorization). There is no
discovery service. A client asks `GatewayDataService.GetTopology`, or
[`GET /cluster/info`](../reference/rest.md), which nodes there are.

---

## GatewayDataService

Package `kiseki.v1.native`. Decided in [ADR-042](../decisions/adr/042-native-gateway-data-service.md).

| Group | Calls |
|---|---|
| Objects | `PutObject`, `PutObjectStream`, `GetObject`, `GetObjectStream`, `DeleteObject`, `HeadObject`, `ListObjects`, `LookupByName` |
| Multipart | `InitMultipart`, `PutPart`, `CompleteMultipart`, `AbortMultipart` |
| [Read pins](#read-pins) | `MakeReadPin`, `ReleaseReadPin`, `GetObjectByPin`, `HeadObjectByPin`, `ListObjectsByPin` |
| Files | `PathLookup`, `Getattr`, `Access`, `Setattr`, `ReadDir`, `Create`, `Mkdir`, `Symlink`, `Readlink`, `Unlink`, `Rmdir`, `RenameWithinShard`, `Read`, `Write`, `Fsync` |
| [Rights of a file](../secure/identities-and-rights.md) | `GetFileRights`, `SetFileRights` |
| [For a cache](#keeping-what-was-read) | `ReadVersion`, `GetCachePolicy` |
| [Leases](#leases-on-files) | `AcquireLease`, `RenewFileLease`, `ReleaseFileLease`, `UnderLease` |
| [Sealed reads](../secure/model.md#native-client-encryption) | `ReadSealed`, `ReadSealedKeys`, `GetTenantKeyState`. Only where both admins allow it |
| Others | `GetNfsPass` (a [certificate for NFS](../clients/nfs.md#who-the-client-is)), `GetTopology` |

- `authorization: Bearer <token>` in the metadata says who calls inside the tenant.
- `x-kiseki-workflow-ref-bin` (16 bytes) ties a request to a [workflow](#workflowadvisoryservice).
- The error of a file call has the name of an errno as its message, such as `ENOENT`.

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

---

## WorkflowAdvisoryService

A program says what it is going to do, and learns how much room its tenant has left. It runs apart from the data: if it is slow or off, no
read or write waits. A cluster's admin and a tenant's can [turn it off](../reference/cli.md#advisory).

| RPC | Type | Description |
|---|---|---|
| `DeclareWorkflow` | Unary | Declare a workflow with a profile and an initial phase. It lives for `ttl_seconds`: an hour if that is 0, and 86,400 at most. Returns a `WorkflowRef` handle. |
| `EndWorkflow` | Unary | End a workflow before its time. |
| `PhaseAdvance` | Unary | Advance to the next phase. There is no way back. |
| `GetWorkflowStatus` | Unary | The current phase. |
| `AdvisoryStream` | Bidirectional streaming | Hints in, one answer for each. The first message names the workflow, and every one after it has to name the same one. |
| `SubscribeTelemetry` | Server streaming | What the tenant uses itself, once a second (see below). |

**Who has a workflow.** The tenant of the certificate that declared it. For everybody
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
[memory for unstored writes](../reference/settings.md#memory-for-unstored-writes) the tenant holds on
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
- Prefetch range (up to 4096 tuples in a hint)
- Affinity pool preference
- Priority class (within policy-allowed maximum)
- Retention intent
- Dedup intent
- Collective checkpoint announcement
- Deadline hint

A hint is counted and answered. No storage decision uses one yet.

---

## ControlService

What belongs to a tenant, and what the cluster's admin sets for it. Any call that is for a tenant's admin takes the tenant from the
certificate.

| Group | Calls | In `kiseki-admin` |
|---|---|---|
| Organizations | `CreateOrganization`, `ListOrganizations`, `GetOrganization` | [`tenant`](../reference/cli.md#tenant) |
| A tenant's buckets | `ListNamespaces` | [`access`](../reference/cli.md#access) |
| Access of a cluster admin | `RequestAccess`, `ApproveAccess`, `DenyAccess`, `ListAccessRequests` | [`access`](../reference/cli.md#access) |
| Quota | `SetQuota`, `GetTenantUsage`, `ListQuotaCeilings` | [`quota`](../reference/cli.md#quota) |
| Holds | `SetRetentionHold`, `ReleaseRetentionHold`, `ListRetentionHolds` | [retention](../secure/retention-and-shred.md#retention-holds) |
| S3 access keys | `CreateAccessKey`, `ListAccessKeys`, `RevokeAccessKey` | [`access-key`](../reference/cli.md#access-key) |
| Identity providers | `ListIdentityProviders`, `ChangeIdentityProviders` | [`identity-provider`](../reference/cli.md#identity-provider) |
| Rights and policies | `GetNamespaceRights`, `SetNamespaceRights`, `GetTenantRights`, `SetTenantRights`, `GetNamespacePolicy`, `SetNamespacePolicy` | [`rights`](../reference/cli.md#rights) |
| Objects without a name | `ListUnnamedObjects`, `NameUnnamedObject`, `RemoveUnnamedObject` | [`unnamed`](../reference/cli.md#unnamed) |
| Shards of a bucket | `MakeBucket`, `GetShardBounds`, `SetShardBounds`, `GetKeptShards`, `KeepShards` | [`shards`, `bucket make`](../reference/cli.md#shards--forwarding) |
| Settings of a bucket | `GetLongestReadPin`, `SetLongestReadPin`, `GetCompression`, `SetCompression`, `GetCryptoBoundary`, `SetCryptoBoundary`, `GetCachePolicy`, `SetCachePolicy` | [`read-pins`](../reference/cli.md#read-pins), [`compression`](../reference/cli.md#compression), [`cache`](../reference/cli.md#cache) |
| Advisory service | `GetAdvisoryPolicy`, `SetAdvisoryState`, `SetAdvisoryLimits`, `SetAdvisoryBounds` | [`advisory`](../reference/cli.md#advisory) |
| A tenant's own key | `FillProposedKey`, `CheckProposedKey`, `RecordKeyShare`, `GetOwnKeyAtNode` | [a tenant's own key](../secure/tenants-own-key.md) |
| Operation records | `GetOperationRecords`, `SetOperationRecords`, `ReadOperationRecords`, `GetRecordLimits`, `SetRecordLimits`, `GetRecordHold`, `SetRecordHold`, `GetRecordPipeline`, `SetRecordPipeline`, `FetchOperationRecords`, `ConfirmOperationRecords`, `GiveUpRecords`, `ListWaitingRecords` | [`operation-records`](../reference/cli.md#operation-records) |
| Maintenance | `SetMaintenanceMode`, for the whole cluster | [`maintenance`](../reference/cli.md#maintenance) |
| Flavors | `ListFlavors`, `MatchFlavor` | |

**Not built:** `CreateProject`, `CreateWorkload` and `SetComplianceTags` answer `UNIMPLEMENTED`; compliance tags are set when an organization or a
bucket is made. `RegisterPeer` and `ListPeers` keep a list and nothing more: no data goes to another cluster.

What holds for all of them:

- **A call that changes something is recorded in the audit log first**, and refused if it cannot be.
- Some go only to the node that leads the control plane. The others answer `FAILED_PRECONDITION`: ask the next one.
- A caller has one change in progress at a time on a node. The next waits, and is refused after 10 seconds.
- **A change that has not answered in 20 seconds returns `DEADLINE_EXCEEDED` and may still take effect.** Look before you repeat it.
- `CreateAccessKey` returns the secret once. If it fails otherwise, there may be a key whose secret nobody has: list the keys and
  revoke it.
- Over TLS the certificate says who asks; `requester_id`, `approved_by` and `denied_by` decide nothing.
- What belongs to another tenant is answered as what does not exist.
- `ListNamespaces` has 10,000 at once, and the list of unnamed objects 1000. `more` says that there are others after the last id.
- A server of one node keeps most of these settings nowhere and answers `UNIMPLEMENTED` or `FAILED_PRECONDITION`.

---

## StorageAdminService

Devices, pools, shards and nodes, for a cluster admin. The on-call certificates have [some of it](../secure/authentication.md#certificates-and-what-each-is-good-for).
**Calls about devices, pools, tuning and repairs are about the node that is asked**, so ask each.

| Call | What it does |
|---|---|
| `ClusterStatus` | Counts of nodes, shards and pools, capacity, leader |
| `ListDevices`, `GetDevice` | The data devices of the node; `GetDevice` counts what is on one |
| `EvacuateDevice`, `CancelEvacuation` | Move all that is on a device to the others of the node, or stop that |
| `RemoveDevice` | Whether a device may be taken out, and which disk it is. Refused unless nothing is on it |
| `ListPools`, `GetPool`, `PoolStatus` | The pools. `capacity_state` of `PoolStatus` is `warning`, `critical` or `readonly` from 70, 85 and 95 %. These are only words: a pool takes data until it is full |
| `CreatePool`, `SetPoolDurability` | Make a pool, and say how it protects data. That cannot be changed once there is data in it |
| `ListShards`, `GetShard` | Members, leader, how far each is |
| `SplitShard`, `MergeShards` | Split one, or merge two that are next to each other |
| `GetSplitsByItself`, `SetSplitsByItself`, `SetMergesByItself` | [When that happens by itself](../reference/cli.md#shards--forwarding) |
| `DrainNode`, `CancelDrain` | Take a node out for good, or keep it after all |
| `ProposeForcedRemoval`, `AnswerForcedRemoval`, `ListForcedRemovals` | Take out a node that does not come back |
| `SetShardMaintenance`, `GetMaintenanceMode` | No new writes for a shard; what is in maintenance |
| `GetTuningParams`, `SetTuningParams` | Only `rebalance_rate_mb_s` can be changed |
| `TriggerScrub`, `RepairChunk`, `ListRepairs` | Check and repair now, and the last 4096 repairs |

Five answer `UNIMPLEMENTED`: `AddDevice` (a node gets its devices by `KISEKI_RAW_DEVICES`), `SetPoolThresholds`, `RebalancePool`, `DeviceHealth`
(use `ListDevices`) and `IOStats` (use `/metrics`). The others in the file are what the servers ask each other, and take only their
certificates.

Each call is counted in `kiseki_storage_admin_calls_total{rpc, outcome}`.

---

## The keyservers

Any keyserver can be asked. One that does not lead answers `UNAVAILABLE`: ask the next one.

| `KeyManagerService` | For |
|---|---|
| `FetchMasterKey`, `ReportRetirement` | storage nodes |
| `CurrentEpoch`, `Health` | the epochs that there are, and whether it is well |
| `RotateSystemKey`, `RetireSystemKeys`, `CancelRetirement`, `DestroySystemKeys` | a cluster admin, with a reason. See [Keys](../secure/keys.md) |

| `TenantKeyStoreService` | For |
|---|---|
| `EnsureTenantKeys`, `FetchTenantKeys`, `FillOwnKey` | storage nodes |
| `ShredTenantKeys`, `RespondTenantShred` | the tenant's admin |
| `RotateTenantKey`, `GetTenantKeyEpochs` | the tenant's admin. See [rotation of a tenant's key](../secure/keys.md#rotation-of-a-tenants-key) |
| `ProposeTenantShred`, `ApproveTenantShred`, `ExecuteTenantShred` | cluster admins. See [destroying a tenant's data](../secure/retention-and-shred.md#crypto-shred) |
| `MarkOwnKey`, `ProposeOwnKey`, `AdoptOwnKey`, `DropOwnKey`, `GetOwnKey` | the tenant's admin. See [a tenant's own key](../secure/tenants-own-key.md) |

**Keys never leave the cluster by this way**: a master key and a tenant's key are given only to a certificate of a storage node.
