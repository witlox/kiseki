# ADR-025: Storage Administration API

**Status**: Accepted (2026-12-15). Its 2026-04-20 adversarial review is resolved in the addendum below (C1–C9, H5, M4); the storage admin service it specifies is built — `storage_admin.rs` is cited by escalation `2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md` §2. Accepted against `specs/theorem.md`: its admin operations are bound by clause (N) via `I-T4` and recorded under clause (A) via `I-A6` and `I-T4c`; enforcement of those rows is tracked in `enforcement-map.md`, not asserted here.
**Date**: 2026-04-20.
**Deciders**: Architect + domain expert.

## Context

Storage administrators need to performance-tune the system similar to
Ceph (`ceph osd pool set`), VAST (management UI), or Lustre (`lctl`).
The current control plane API handles tenant lifecycle but has **no
storage admin surface** — no pool management, device management,
performance tuning, or cluster-wide observability.

**API-first principle**: All admin interactions go through gRPC APIs.
CLI (`kiseki-cli`), Web UI, and job orchestrators (Ansible, Terraform)
are wrappers around these APIs. No SSH-and-edit-config path.

## Decision

### Admin API surface (new gRPC service)

```protobuf
service StorageAdminService {
  // === Device management ===
  rpc ListDevices(ListDevicesRequest) returns (ListDevicesResponse);
  rpc GetDevice(GetDeviceRequest) returns (DeviceInfo);
  rpc AddDevice(AddDeviceRequest) returns (AddDeviceResponse);
  rpc RemoveDevice(RemoveDeviceRequest) returns (RemoveDeviceResponse);
  rpc EvacuateDevice(EvacuateDeviceRequest) returns (EvacuateDeviceResponse);
  rpc CancelEvacuation(CancelEvacuationRequest) returns (CancelEvacuationResponse);

  // === Pool management ===
  rpc ListPools(ListPoolsRequest) returns (ListPoolsResponse);
  rpc GetPool(GetPoolRequest) returns (PoolInfo);
  rpc CreatePool(CreatePoolRequest) returns (CreatePoolResponse);
  rpc SetPoolDurability(SetPoolDurabilityRequest) returns (SetPoolDurabilityResponse);
  rpc SetPoolThresholds(SetPoolThresholdsRequest) returns (SetPoolThresholdsResponse);
  rpc RebalancePool(RebalancePoolRequest) returns (RebalancePoolResponse);

  // === Performance tuning ===
  rpc GetTuningParams(GetTuningParamsRequest) returns (TuningParams);
  rpc SetTuningParams(SetTuningParamsRequest) returns (SetTuningParamsResponse);

  // === Cluster observability ===
  rpc ClusterStatus(ClusterStatusRequest) returns (ClusterStatus);
  rpc PoolStatus(PoolStatusRequest) returns (PoolStatus);
  rpc DeviceHealth(DeviceHealthRequest) returns (stream DeviceHealthEvent);
  rpc IOStats(IOStatsRequest) returns (stream IOStatsEvent);

  // === Shard management ===
  rpc ListShards(ListShardsRequest) returns (ListShardsResponse);
  rpc GetShard(GetShardRequest) returns (ShardInfo);
  rpc SplitShard(SplitShardRequest) returns (SplitShardResponse);
  rpc SetShardMaintenance(SetShardMaintenanceRequest) returns (SetShardMaintenanceResponse);

  // === Repair and scrub ===
  rpc TriggerScrub(TriggerScrubRequest) returns (TriggerScrubResponse);
  rpc RepairChunk(RepairChunkRequest) returns (RepairChunkResponse);
  rpc ListRepairs(ListRepairsRequest) returns (ListRepairsResponse);
}
```

### Tuning parameters

Storage admins tune at four levels: **cluster → pool → tenant → workload**.
Lower levels inherit from higher, can only narrow (not broaden).

#### Cluster-wide tuning

| Parameter | Default | Range | What it controls |
|-----------|---------|-------|-----------------|
| `compaction_rate_mb_s` | 100 | 10-1000 | Background compaction throughput cap |
| `gc_interval_s` | 300 | 60-3600 | How often GC scans for reclaimable chunks |
| `rebalance_rate_mb_s` | 50 | 0-500 | Background rebalance/evacuation throughput |
| `scrub_interval_h` | 168 (7d) | 24-720 | How often integrity scrub runs |
| `max_concurrent_repairs` | 4 | 1-32 | Parallel EC repair jobs |
| `stream_proc_poll_ms` | 100 | 10-1000 | View materialization poll interval |
| `inline_threshold_bytes` | 4096 | 512-65536 | Below this, data inlined in delta |
| `raft_snapshot_interval` | 10000 | 1000-100000 | Entries between Raft snapshots |

#### Per-pool tuning

| Parameter | Default | Range | What it controls |
|-----------|---------|-------|-----------------|
| `ec_data_chunks` | 4 (NVMe) / 8 (HDD) | 2-16 | EC data fragment count |
| `ec_parity_chunks` | 2 (NVMe) / 3 (HDD) | 1-8 | EC parity fragment count |
| `replication_count` | 3 | 2-5 | For replication pools (not EC) |
| `warning_threshold_pct` | per ADR-024 | 50-95 | Capacity warning level |
| `critical_threshold_pct` | per ADR-024 | 60-98 | Capacity critical level |
| `readonly_threshold_pct` | per ADR-024 | 70-99 | Read-only level |
| `target_fill_pct` | 70 (SSD) / 80 (HDD) | 50-90 | Rebalance target fill level |
| `chunk_alignment_bytes` | 4096 | 512-65536 | On-disk alignment (RDMA/NVMe) |
| `prefer_sequential_alloc` | true | bool | Allocate sequentially in pool file |

#### Per-tenant tuning (via ControlService, existing)

| Parameter | Existing API | What it controls |
|-----------|-------------|-----------------|
| `quota.capacity_bytes` | SetQuota | Tenant capacity ceiling |
| `quota.iops` | SetQuota | IOPS limit |
| `quota.metadata_ops_per_sec` | SetQuota | Metadata op rate limit |
| `dedup_policy` | CreateOrganization | Cross-tenant vs isolated dedup |
| `compliance_tags` | SetComplianceTags | Regulatory constraints |

#### Per-workload tuning (via ControlService + Advisory)

| Parameter | API | What it controls |
|-----------|-----|-----------------|
| `workload.quota` | CreateWorkload | Workload-level capacity/IOPS |
| `advisory.hints_per_sec` | Advisory ceilings | Hint submission rate |
| `advisory.prefetch_bytes_max` | Advisory ceilings | Prefetch budget |
| `advisory.profile` | Advisory profiles | Allowed hint profiles |

### Observability API

#### ClusterStatus response

```protobuf
message ClusterStatus {
  uint32 node_count = 1;
  uint32 healthy_nodes = 2;
  uint64 total_capacity_bytes = 3;
  uint64 used_bytes = 4;
  uint32 pool_count = 5;
  uint32 shard_count = 6;
  uint32 active_repairs = 7;
  uint32 evacuating_devices = 8;
  repeated PoolSummary pools = 9;
}
```

#### PoolStatus response

```protobuf
message PoolStatus {
  string pool_id = 1;
  PoolHealth health = 2;
  uint64 capacity_bytes = 3;
  uint64 used_bytes = 4;
  uint32 device_count = 5;
  uint32 healthy_devices = 6;
  uint32 chunk_count = 7;
  // Performance metrics (rolling 60s window)
  double read_iops = 8;
  double write_iops = 9;
  double read_throughput_mb_s = 10;
  double write_throughput_mb_s = 11;
  double avg_read_latency_ms = 12;
  double avg_write_latency_ms = 13;
  double p99_read_latency_ms = 14;
  double p99_write_latency_ms = 15;
}
```

#### Streaming events

```protobuf
message DeviceHealthEvent {
  DeviceId device_id = 1;
  DeviceState old_state = 2;
  DeviceState new_state = 3;
  string reason = 4;
  uint64 timestamp_ms = 5;
}

message IOStatsEvent {
  string pool_id = 1;
  double read_iops = 2;
  double write_iops = 3;
  double read_throughput_mb_s = 4;
  double write_throughput_mb_s = 5;
  uint64 timestamp_ms = 6;
}
```

### Admin personas and API mapping

| Persona | Typical actions | APIs used |
|---------|----------------|-----------|
| **Cluster admin** | Add/remove nodes, set cluster params, view health | StorageAdminService (all), ClusterStatus |
| **Storage admin** | Create pools, tune EC, set thresholds, rebalance | Pool*, SetTuningParams, PoolStatus |
| **Tenant admin** | Set quotas, compliance, retention, advisory | ControlService (existing) |
| **Workload admin** | Tune advisory, prefetch, dedup hints | Advisory (existing) + workload quota |
| **On-call/SRE** | View health, trigger repair, check alerts | ClusterStatus, DeviceHealth stream, TriggerScrub |

### CLI mapping (kiseki-cli)

```
kiseki cluster status              → ClusterStatus
kiseki pool list                   → ListPools
kiseki pool status fast-nvme       → PoolStatus
kiseki pool create --name bulk-hdd --class HddBulk --ec 8+3
kiseki pool tune fast-nvme --warning-pct 75 --target-fill 70
kiseki device list                 → ListDevices
kiseki device add /dev/nvme2n1 --pool fast-nvme
kiseki device evacuate dev-uuid    → EvacuateDevice
kiseki device health --watch       → DeviceHealth stream
kiseki tune set --compaction-rate 200 --gc-interval 120
kiseki shard list                  → ListShards
kiseki shard split shard-uuid      → SplitShard
kiseki repair scrub --pool fast-nvme
kiseki iostat --pool fast-nvme     → IOStats stream
```

### Authorization model

| API | Who can call | Auth |
|-----|-------------|------|
| StorageAdminService (all) | Cluster admin only | mTLS cert with admin OU |
| ControlService (tenant ops) | Tenant admin | mTLS cert with tenant OU |
| Advisory (workload ops) | Workload identity | mTLS cert + workflow token |
| Read-only observability | Cluster admin, SRE | mTLS cert with admin/sre OU |

Tenant admins **cannot** access StorageAdminService. They see their
own quotas and compliance tags, not pool health or device state.
This preserves the zero-trust boundary (I-T4).

## Consequences

- Full API-first admin surface — no SSH-and-edit needed
- CLI, UI, automation all use the same gRPC APIs
- Performance tuning at four levels with inheritance
- Streaming observability for real-time monitoring
- Clear authorization boundary between cluster admin and tenant admin
- Significantly expands the gRPC surface (20+ new RPCs)

## References

- ADR-024: Device management and capacity thresholds
- ADR-005: EC and chunk durability
- ADR-020: Workflow advisory (workload-level tuning)
- Ceph: `ceph osd pool set` command reference
- Lustre: `lctl set_param` tunables
- I-T4: Zero-trust infra/tenant boundary

---

## Addendum: Adversarial Review Resolutions (2026-04-20)

### C1: Per-tenant resource usage → ControlService, not StorageAdminService

Per-tenant resource usage (capacity, IOPS attribution) is exposed via
**ControlService** with tenant-admin authorization, NOT via StorageAdminService.
Cluster admin sees pool-level aggregates only. Tenant admin sees their
own usage. This preserves I-T4.

```protobuf
// In ControlService (not StorageAdminService):
rpc GetTenantUsage(GetTenantUsageRequest) returns (TenantUsage);
// Requires tenant admin cert (mTLS OU = tenant ID)
```

Clarified 2026-12-19 (D26a-ii, owner decision): the tenant is named by
the certificate's one canonical SAN `spiffe://kiseki/tenant/<org_id>`
(I-NG21, I-Auth3), not by an OU. The OU carries the role: a tenant admin's
certificate has the tenant SAN plus `OU=tenant-admin`. A certificate with
the tenant SAN and no role OU is a workload's, with data access only: it
is not a tenant admin for `ControlService`, and it may not acknowledge or
run a crypto-shred.

### C2: Per-device I/O stats added

```protobuf
rpc DeviceIOStats(DeviceIOStatsRequest) returns (stream DeviceIOStatsEvent);

message DeviceIOStatsEvent {
  string device_id = 1;
  double read_iops = 2;
  double write_iops = 3;
  double read_latency_p50_ms = 4;
  double read_latency_p99_ms = 5;
  double errors_per_sec = 6;
  uint64 timestamp_ms = 7;
}
```

### C3: Shard health observability added

```protobuf
rpc GetShardHealth(GetShardHealthRequest) returns (ShardHealthInfo);

message ShardHealthInfo {
  string shard_id = 1;
  uint64 leader_node_id = 2;
  uint32 replica_count = 3;
  uint32 reachable_count = 4;
  uint32 recent_elections = 5;
  uint64 commit_lag_entries = 6;
}
```

### C4: EC parameters immutable per pool

**New invariant I-C6**: EC parameters (data_chunks, parity_chunks) are
immutable per pool. `SetPoolDurability` applies only to NEW chunks.
Existing chunks retain their original EC configuration. Explicit
re-encoding via `ReencodePool` RPC (long-running, cancellable).

### C5: Compaction rate validation

Protobuf-level validation: `compaction_rate_mb_s ∈ [10, 1000]`.
API rejects values outside range. Audit event on every change.

### C6: Inline threshold is prospective

**New invariant I-L9**: A delta's inlined payload is immutable after
write. `inline_threshold_bytes` changes do NOT retroactively affect
existing deltas. Old and new thresholds coexist in the log.

### C7: RemoveDevice requires evacuated state

**New invariant I-D5**: `RemoveDevice` rejects if device state is not
`Removed` (post-evacuation). Precondition: `EvacuateDevice` must
complete first. Error code: `DEVICE_NOT_EVACUATED`.

### C8: Pool modifications audited to affected tenants

**New invariant I-T4c**: Cluster admin modifications to pools containing
tenant data (SetPoolDurability, EvacuateDevice) are audit-logged to
the affected tenant's audit shard. Tenant admin can review.

### C9: Tuning change audit trail

**New invariant I-A6**: All tuning parameter changes via SetTuningParams
are recorded in the cluster audit shard with parameter name, old value,
new value, timestamp, and admin identity.

### H5: SRE roles defined

| Role | Access |
|------|--------|
| `cluster-admin` | Full StorageAdminService (read + write) |
| `sre-on-call` | Read-only: List*, Get*, Status, Health streams |
| `sre-incident-response` | SRE + TriggerScrub, RepairChunk |

Enforced via mTLS certificate OU field. Clarified 2026-12-19 (D29f):
the OU string is the role name (`admin` for `cluster-admin`); a
certificate carries exactly one role OU, and each role's RPCs are an
explicit closed list of names, never a prefix match.

### M4: DrainNode added

```protobuf
rpc DrainNode(DrainNodeRequest) returns (stream DrainNodeProgress);
```

Internally evacuates all devices on the node, then removes them.
Idempotent, safe to retry.

### Amendment (2026-12-15): internal `SubmitControlCommand`

Split escalation `2026-12-15-split-writes-two-raft-groups-from-one-leader.md`,
option 1 (owner's decision): `SplitShard` and `MergeShards` run on the
leader of the shard they rewrite, and their one control-plane write is
forwarded to the control-plane leader. The service therefore gains one
internal, node-to-node RPC, `SubmitControlCommand`. It is not an operator
API: under TLS it admits only fabric node certificates
(`spiffe://cluster/fabric/node-*`); a plaintext server has the posture of
every other RPC here. It lives on this service, not on `ControlService`,
because `ControlService` is implemented in `kiseki-control`, which cannot
reach the server's control-plane Raft group. The surface is 27 RPCs.

> **Amended 2026-12-21 (owner decision D41).** A node credential acting
> outside its forwarding role is inside A-E4 for clause (A), so this RPC
> binds its caller rather than trusting it. The plaintext posture above
> gives way:
> - The RPC carries only the commands a follower forwards: `PrepareSplit`,
>   `RecordSplit` and `AbandonSplit` (ADR-033 §3a, 2026-12-25),
>   `SetRetentionHold`, `ReleaseRetentionHold`, and `PrepareMerge`,
>   `RecordMerge` and `AbandonMerge` (ADR-034 §2a, 2026-12-25). Anything else is refused (PERMISSION_DENIED).
> - A production leader **refuses a plaintext call**, as it does for
>   `ForwardAuditEvent`. A dev or test leader still admits one, unbound.
> - Under TLS the caller's one fabric id must bind to exactly one current
>   control-plane voter other than the leader itself (D32a binding).
> - A `PrepareSplit` must name the caller as the new shard's leader
>   (2026-12-25; before, `RecordSplit`). The other two report what the log of
>   the source shard has decided, and whoever leads the shard by then sends
>   them. The control-plane leader looks for that in its own replica of the
>   shard, and refuses (UNAVAILABLE) what is not there, and what is about a
>   split that it does not know yet.
> - The leader's relay record, committed before proposing (built
>   2026-12-23, below).
> - A split's payload (now that of `PrepareSplit`) is checked in control-plane **apply**, the same way
>   on every replica, for forwarded and local proposals alike (architect
>   verdict, 2026-12-21):
>   - the source must have exactly one owner, and the command must name it;
>   - the midpoint must be exactly the source range's midpoint (ADR-033 §3);
>   - non-empty members must include the new leader;
>   - an existing new shard id is refused unless the command is an exact
>     retry.
>
>   A refused or duplicate split fires no apply hook. Still open: a bound
>   voter can split a shard it does not lead, because the map's
>   `leader_node` is best-effort and not checked.
>
> **Built 2026-12-23 (D41 step 4).** The leader commits a record of the
> forwarded command to the audit log before it proposes it, naming the
> forwarding node's certificate. If it cannot, it proposes nothing. The
> record does not repeat which admin the node claims to act for: a
> compromised node could claim any. The node's own record names the admin.

### Amendment (2026-12-20): internal `ForwardAuditEvent`

D29a step 2c-2 / D38b S3, with owner decision D38a (audit forwarding goes over
the management plane): a follower hands each audit event to the audit
group's leader through a second internal, node-to-node RPC,
`ForwardAuditEvent`.

- Like `SubmitControlCommand`, it is not an operator API. The guard admits
  fabric node certificates only.
- Unlike `SubmitControlCommand`, the handler **requires mTLS in
  production**. A plaintext connection carries no certificate, so it has no
  authenticated origin, and a production leader refuses it. A dev or test
  leader accepts a declared origin instead (D39a, below).
- The leader takes the caller's one fabric id from its certificate, binds it
  to exactly one current Raft voter (D32a), and records that voter as the
  origin. Over mTLS the request names no origin.
- On a plaintext dev or test cluster only (D39a, 2026-12-21), the request
  may carry `declared_origin`, the sender's fabric id. The leader binds it
  as it would a certificate's id. It is used only when the call has no
  certificate, a certificate always wins, and a production leader refuses
  any plaintext forward. It is unauthenticated: on plaintext any caller
  can claim any voter.
- The request does carry `origin_incarnation` (2026-12-21): a random,
  non-zero value taken fresh at every server start and never persisted. It
  names no identity, but scopes the idempotency key `(origin,
  origin_incarnation, origin_seq)`, so a restarted, re-imaged or cloned node
  is never taken as retrying an earlier boot's records. 0 is refused. This
  holds while forwarding retries only in-process; a durable forward queue
  would need a key that outlives the boot.
- A non-leader answers UNAVAILABLE and never proxies.
- Each origin is rate-limited at 1000/s with a burst of 2000 (D32b).
- The event type is a closed enum, so an unknown value is refused, never
  read as `AdminAction`.

The surface is 28 RPCs.

### Amendment (2026-12-22): `ForwardAuditEvent` admits a keyserver

`I-A7` and ADR-057 §1 require key rotation and key destruction to be
recorded in the audit log. The keyserver (ADR-007) performs both and is not
a member of the audit group, so it records them through this RPC.

- The guard admits a certificate with exactly one
  `spiffe://cluster/keyserver/<id>` SAN for `ForwardAuditEvent`, and for no
  other RPC of this service.
- The handler accepts only `KeyRotation` and `KeyDestruction` from it. Any
  other event type is refused.
- A certificate that names both the keyserver and the fabric role is
  refused.
- The recorded origin is `keyserver/<id>`. A node's identity is a host
  name, which has no `/`, so the two cannot be confused.
- Each keyserver has its own rate limit, equal to a node's.
- As for a node, the actor and tenant in the record are the caller's claim;
  the origin is what its certificate proves.

The surface is still 28 RPCs.

### Amendment (2026-12-27): internal `RefreshProviderKeys`

ADR-059 D2 has the control-plane leader fetch the signing keys of a tenant's identity
providers. A node that sees a token with a key that it does not know asks the leader to look.

- Like `SubmitControlCommand`, it is not an operator API. The guard admits fabric node
  certificates only, the handler binds the caller to one current voter other than itself, and
  production refuses a plaintext call.
- It carries the tenant's id and nothing else, so it cannot make the leader ask an address: that
  comes from the tenant's settings and has to be on a host that the operator permits.
- The leader asks the providers of one tenant at most once a minute, whoever calls.

The surface is 29 RPCs.

### Amendment (2026-12-27): internal `ChangePolicyFor`

ADR-059 D9 lets whoever may change a namespace's rights set its policy over S3. Any node takes
that call, and only the control plane's leader can judge it in the state that it changes.

- Like `RefreshProviderKeys`, it is not an operator API. The guard admits fabric node
  certificates only, the handler binds the caller to one current voter other than itself, and
  production refuses a plaintext call.
- It names the tenant, the namespace, whom the node's client showed itself to be, and the text of
  the policy or that there be none. The leader judges that identity by the namespace's rights. A
  node cannot say that its client is the tenant's admin.
- It cannot change a list. A policy only narrows what the lists give, so a bad node could shut
  people out or undo a policy with it, and not let in whom no list lets in. The record names the
  node by its certificate, since it could name any identity.
- The answer says "not allowed" in a field of its own, apart from the refusal of the call.

The surface is 30 RPCs.

### Amendment (2026-12-28): the forced removal of a dead node

ADR-047 R3-13 lets two cluster admins force a dead node out although other voters are missing.

- `ProposeForcedRemoval` and `AnswerForcedRemoval` are a cluster admin's (`OU=admin`), and take the
  person from the certificate. They are refused without TLS in every profile, and by every node but
  the control plane's leader, which the refusal names. No node can pass them on for somebody, so
  their commands are not among those that `SubmitControlCommand` takes.
- `ListForcedRemovals` is a read, for on-call staff too.
- `MissingVoters` and `ForcedRemovalHolds` are between nodes. The guard admits fabric node
  certificates only, and production refuses a plaintext call. The first says which voters of the
  shards that this node leads would be missing beside a node; the second, asked of the leader,
  whether an approved request still holds. Neither changes anything.

The surface is 35 RPCs.

### Amendment (2026-12-28): the records of operations

ADR-009, amendment of the same day. A node keeps the records of data operations in files and in
segments, and the audit group keeps what there is of them. `OperationRecords` is how a node that
does not lead the group tells it, and asks what it knows of the node.

- It is not an operator API. The guard admits fabric node certificates only, the handler binds the
  caller to one current voter other than itself, and production refuses a plaintext call.
- A node may tell and ask about its own records only. Otherwise it could say that another's are
  complete, or put a segment in the place of another's. About its own it is believed: a node
  that is taken over can leave out what it did itself, as with every other record that it makes.
- It is sent again when its answer was lost, and changes nothing the second time.

The surface is 36 RPCs.

### Amendment (2026-12-29): a keyserver asks what has to be retained

ADR-010 §3: before a tenant's keys are destroyed, somebody has to know its compliance tags and
retention holds. The control plane does, and the keyserver is not a member of it.
`TenantRetention` is how it asks.

- It is not an operator API. The guard admits a certificate with exactly one
  `spiffe://cluster/keyserver/<id>` SAN, and nobody else. Without TLS it is refused in every profile.
- The answer has the number of the tenant's namespaces for each combination of "has to be retained"
  and "is under a hold", and the id of one of them. It changes nothing.
- Any node with a control plane answers, after it has applied all that was committed when it was
  asked. One that cannot confirm how far that is does not answer. A server on its own says that it
  is, which is for the keyserver to judge (ADR-010, amendment of the same day).

The surface is 37 RPCs.
