# ADR-025: Storage Administration API

**Status**: Accepted (2026-12-15). Its 2026-04-20 adversarial review is resolved in the addendum below (C1–C9, H5, M4); the storage admin service it specifies is built — `storage_admin.rs` is cited by escalation `2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md` §2. Accepted against `specs/theorem.md`: its admin operations are bound by clause (N) via `I-T4` and recorded under clause (A) via `I-A6` and `I-T4c`; enforcement of those rows is tracked in `enforcement-map.md`, not asserted here.
**Date**: 2026-04-20.
**Deciders**: Architect + domain expert.

> **Not built (2027-01-01).** These answer `UNIMPLEMENTED` and say what there is
> instead; until today they answered as if they had done something:
> - `SetPoolThresholds`: nothing acts on a threshold. `PoolStatus` names a
>   pool's state at 70, 85 and 95 % for every class of device, not at the values
>   of ADR-024, and a pool takes data until it is full.
> - `RebalancePool`: nothing moves data to fill devices alike.
> - `DeviceHealth` and `IOStats`: nothing produces an event.
> - `SetTuningParams`, if it changes a parameter that nothing reads. Only
>   `rebalance_rate_mb_s` is read, by an evacuation. Nothing is stored or
>   recorded as applied then. To send a stored value again is no change.
>
> The role check comes first, so a caller without the role still gets
> `PERMISSION_DENIED`. The decision below stands.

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
run a crypto-shred. A third kind, with `OU=audit-receiver` (2027-01-01), only
fetches the tenant's audit records (ADR-009 §7), and has no data access.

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
> - A `PrepareSplit` must name as the new shard's members the voters that the source shard has in the control-plane leader's own replica
>   of it, and one of them as its leader; else it is refused (UNAVAILABLE). *(Amended 2026-12-31. Before, it had to name the caller as the leader, so the source shard's leader had to send it, and `SplitShard` was
>   passed on to that node under a node's certificate, which `authorize` refuses: with TLS an admin could only split a shard at its leader. Now the node that is asked reserves the split itself, and the audit log names the admin. What the
>   members were, nobody had looked at.)* The other two report what the log of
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

### Amendment (2026-12-30): quotas (I-T2), rev 8 after two design reviews, three of the code of capacity and three of that of the rates

*Architect default, except where another decision is named.* `SetQuota` has been here from the start and nothing enforced one, so
since 2026-12-21 it is refused. This says what a quota is, who sets it, and where it is asked for. The rule is proven
(`quota_op_admitted`, `quota_child_within_parent`) and waits for a caller. What ADR-045 §D6 waited for, that a request says whose it
is, is there since ADR-058 and ADR-059.

**Q1. Two levels of the tenant, and its buckets.**

| | set by | capacity | data operations a second | metadata operations a second |
|---|---|---|---|---|
| the ceiling of a tenant | a cluster admin | yes | yes | yes |
| what a tenant allows itself | the tenant's admin | yes | yes | yes |
| a bucket or namespace | the tenant's admin | yes | no | no |

- What holds for a tenant is the lower of the first two, for each number by itself. **0 means no limit**, as in ADR-045 §D3, and is
  what holds before anybody sets one. A field that is left out of `SetQuota` is not changed: the fields of `Quota` become `optional`,
  which is the same on the wire.
- A tenant's admin cannot set more than the ceiling, and a bucket not more than what holds for the tenant
  (`quota_child_within_parent`; "no limit" is the largest number for the parent, and what the child does not set is not compared). A
  ceiling that is lowered later is not refused for that: the lower one holds. The buckets
  together may have more than the tenant; then the tenant's limit is what stops them.
- The cluster's own tenant has no quota, and nothing that a node does for itself is asked for: the segments of the audit log,
  applying the log, slabs, sealing again, giving an unnamed object its name back.
- **Workloads.** I-T2 has a quota for each workload. No credential names one (I-Auth3, G53), so there is nothing to count by, and
  `CreateProject` and `CreateWorkload` go on refusing a quota. A bucket is what a tenant can give a workload of its own, and its
  capacity can be limited. `theorem-gaps.md` G62.
- Quotas for each device class (ADR-045 §D6) are not part of this. They bound a pool, not a tenant.

**Q2. Where it is kept.** In the control plane's log, as advisory policies are (ADR-021 §14), one command for each change, which is
judged when it is applied. Each change is on record before it happens (I-A7), in the tenant's log, with the numbers before and after.
A node decides by its own copy, however old it is: a quota is no matter of access, and `control-plane.feature` has it so ("Quota
enforcement during control plane outage"). A copy that was never confirmed since the node started is none: until then what would
grow is told "again later". Operations (Q4) are let in until then: nobody has more of anything afterwards because there were too many for a
while, and reading need not stop. A server of one node has no control group, and refuses `SetQuota`.

**Q3. What capacity counts.** The lengths of the tenant's objects and files as their clients see them: one that is stored compressed,
shared with another by deduplication, inline or in six fragments counts the same (F-3 of the review of ADR-045).
- *Replaced and deleted ones* do not count from the moment that they are. Bytes that nobody can read any more and that wait to leave the
  disks (minutes, or a day for parts of an upload that nobody completed) are not bounded by this but by the pools. **Under a
  retention hold replaced ones do not leave, so they count** as long as a hold covers the namespace; `GetTenantUsage` shows them by
  themselves. What is *deleted* under a hold has no row, and is not counted, so under a hold a quota does not bound the disks: who
  deletes before each write gets around it. The reclaim fence counts all holds of the cluster (I-C2b), so while there is any, the bytes
  of other tenants do not leave either. Those are not counted for them, and only the pools bound them. Nothing makes versions today; where
  they are kept, each counts.
- **The sum.** Each node has the rows of all shards today (D28g, stage 1), so each knows it by itself. Stage 2 will have to add up nodes.
  The composition store keeps two numbers for each namespace, what counts and what was replaced, and changes them in the batch
  that changes the rows, so a crash cannot part them. Several shards can have rows of one namespace, and each applies its log in a
  task of its own: reading a number, adding to it and committing the batch is done by one at a time, or two of them would write over each
  other.
- *It is counted anew* from the rows, some time after each start and once a day, in one snapshot that has the rows and the numbers. A
  difference is added to what is stored by then, and logged as an error. The numbers can be below nothing in between, so they have a sign. A
  store that has no numbers yet is counted when it is opened. The rows are gone through
  apart from the threads that answer clients, and the node rests between parts. It ends when the server is told to stop.
- *What waits to be applied* counts by what it adds, from the moment that its write is let in until the store has it, the write is
  refused, its outcome is not known, or 60 s have passed since it was acknowledged (`HELD_WAIT_MAX`), as such a row may never come. If it
  comes later, it counts as a row. It can stay up to ten seconds longer, as a node looks for such ones only then.
- *For a moment a row counts twice*: it is in the store, and its write's room has not been given back yet. An object that is written over
  counts beside the new one until that is stored. So a request that would be refused, and would not if nothing were waiting to be applied, waits for up to
  a second in all, and one at a time for each tenant looks every 20 ms whether it has been.
- *Uploads* count by the parts that are there. The completion takes that over and asks for nothing more. The parts stop counting when
  the object is in the store, whoever was told what. Other nodes do not see parts, so a
  node tells them how many bytes it has, with the numbers of Q4; who has not told for 3 s has none. For a second or two another node can count
  both the object and the parts, so before a node refuses it asks the others anew. An upload that will replace an object needs room for both until it is
  complete, as nothing says before then what it replaces.

**Where capacity is asked:** by a write before its first byte is stored, by each part of an upload, by an NFS WRITE before the node keeps it in
memory, and by a change of a file's size that makes it longer (SETATTR, or an OPEN or CREATE with a size). What makes a file shorter or leaves it
as long is not asked, also above the limit, and so is no delete. Directories,
links and empty files have no length and are bounded by the third number only.
- **An object needs room for all of it**, also where it takes the name of an older one: until it is stored both are there, as with an upload in
  parts. Who is at the limit deletes first. Counting only the difference was built and taken back: somebody can give the older object another name
  while the write is on its way, and then both stay, as often as one likes. To have the log judge each such write by what it replaces would close that, but a write
  that the log refuses leaves its references to chunks behind (ADR-040 §D12), so the disks would fill instead.
- *A file over NFS or a mount* is asked for by what it grows, as each flush names the version that it was made from. If somebody stored another version meanwhile, the flush is made
  anew from that one, and **is asked again**: that version may be shorter, and somebody else may have the room by now. A COMMIT can then end with `DQUOT`.
  The buffer keeps for which version its room was asked, so nothing is sent for another one, whatever ended the request in between. A WRITE that
  was asked for beside such a flush is asked again too. If a request of somebody else has the file stored, the refusal is counted as that one's.
- *A condition comes first.* A write with `If-None-Match` or `If-Match` whose condition does not hold is told so (412), and not that there is no room.
- **Where a hold covers the namespace** the old version stays, so what is asked for is the whole new length. For a file over NFS or a mount that is
  the length of the file, once for each version that is stored: when a WRITE begins a buffer, and again when one begins after a flush.
- **What was let in stays let in.** What an NFS WRITE was let in with goes over to its flush, which is not asked, also not after the
  limit was lowered, unless it has to follow another version than the one that the WRITE was let in for. Else a COMMIT could drop what the client was told is taken, and renew the verifier for everybody. The flush goes through
  the same write as an S3 PUT and says that it was asked for. What a buffer holds is worked out from its length and the stored one, not added
  up for each WRITE.
- *A mount* keeps what a program writes on the client until the flush, so that is where it hears of it: `fsync` or `close` ends with
  `EDQUOT`, and what was not sent is gone, as with any network file system that has quotas. It is told so in the manual.
- **How far over it can go:** each node counts what it has let in itself at once, and what others have let in once their rows are
  here, or for parts within a second or two. So the most is what the other nodes let in within that time. A node that is behind lets in more. A limit that cannot be
  passed would take a round of the log before each write, which ADR-045 §D6 refused.
- **Before it refuses** a node makes sure that it is not behind: it asks the shards that its own copy of the map names for the tenant, all at once,
  what they have committed, waits until it has applied that, and looks again. All of that takes a second at most. **A shard that does
  not answer counts as it is here, and the answer is `QuotaExceeded` all the same**: a client that is told "later" for ever is worse
  than one that is refused wrongly by as much as this node is behind. The control plane is not asked. There is one such check at a time for a tenant
  and node, those who come meanwhile get its answer, and the next begins ten seconds after the last at the earliest. Until
  then the node goes by its own rows, which a delete changes as soon as it is applied here.

**Q4. What the two rates count.** Each request of a client for which I-NG7 has an operation, once, **whether or not it is recorded**:
reading, writing, sending a part and completing an upload are data operations, all others metadata operations. The length does not
matter. What nodes do among themselves is not counted, nor is the advisory service, which has limits of its own.
- **Nobody waits at the server.** Who finds the second used up is told "later" at once. Waiting there would keep the bodies of the requests
  in memory, up to 64 MiB each, and over NFS a whole connection would wait with it.
- *Over NFSv4* each operation of a COMPOUND is asked for by itself, and the first one that is too much ends it: the client sees what was done before
  that. After a change of a name or of attributes most clients ask in the same COMPOUND how the file is now, and some make the change again if that has no answer. So up to four looks
  (`GETATTR`, `ACCESS`, `LOOKUP`, …) behind such a change are let in with it. They count, so what comes after them finds less room, but are not owed. By that a second can have up to four looks
  more for each change that was let in. Behind reading and writing they wait like others, as those can be done again. A client that sends more operations of a kind
  in one COMPOUND than its node lets in within a second does not get through with it, however often it asks. The pNFS data server gives no looks away, as it has none.
- *A change of a name over NFS that had no answer, or was told to ask again, may have been made.* The server knows it for a minute, so that a repetition is no new change
  (I-L16). If the repetition is held back for the rate, the minute begins again, for eleven minutes in all. So nobody is let past the limit for it. (Rev 7 let them
  through. But a client can send a removal and hang up as often as it likes.) It is the names that say what is a repetition: another change of the same client keeps nothing alive, or
  a new file under other names could be taken for the old one. *What is left of that:* whoever acts as the same identity (without tokens that is the whole tenant), makes the same name
  again and removes it while the first removal is remembered, is told that it is done when it is not. That could happen for a minute before. It is the handle of the directory and the name that are compared, and nothing is
  looked up, as nobody waits for a rate. Over NFSv4 the operation that is refused has to be the change itself. A client that looks at something first in the same COMPOUND is mostly refused at that, and its change is known for the one minute. The
  mode that a client sends after an exclusive create of NFSv3 is waited for as long. Once it is set, a repetition is an ordinary change of the mode, as clients give it a new number. A repeated WRITE or change of the size is known for a minute only, as before: held back for longer, it is made again, and can go over what somebody else wrote in between. A mount gives a
  change of a name up after 30 s.
- *A COMMIT of a file of which something may be stored* is told so for two to three minutes (ADR-040 §D12). Then the server, which looks once a minute, renews the verifier, once for all such files, so who comes later, as it was
  held back, sends its data again. Until rev 7 it was told that all is stored.
- *Who is turned away for what they showed* (a token or a key that does not hold) is told that, whatever is used up, and is **not** counted: nobody has
  shown for whom they ask. They are on record. Who shows only the certificate of the tenant, and nobody in it, is one of the tenant and counts: whoever has it can use up the
  tenant's rate, as they could read what everybody may read. Rights keep them from the data and not from asking.
- *Nothing is owed.* What was let in is never taken off a later second, not after a limit was lowered, nor when a node's share gets smaller. (Rev 7 had debts. The share they were
  paid from shrinks when the tenant goes to other nodes, and it could be shut out of one for hours.)
- *Leases:* to take one counts as an operation on metadata, as it is a change of the shard and two audit records. To renew it or to give it back
  does not count, or it would run out while its holder waits. The audit log has the lease, and not the refusal.
- **The shares.** It is a rate for the whole cluster, and clients come to any node. Each second a node asks the others how many each tenant
  with such a limit asked of them in the last one, with those that were refused. There are `n` nodes, itself among them.
  - If the tenant asked for less than the limit, a node lets in what was asked there and an `n`th of what is left. So a tenant can go to another node with single requests.
  - Otherwise it is `limit × (asked here × n + 1) / (n × (asked of all + 1))`. All nodes that nobody asks weigh as much as one request together: a tenant that uses one node of a hundred
    has nearly all of its limit there.

  Both add up to the limit where the nodes know the same numbers, so the number for this node is taken before it asks the others. What is less than one request is kept for the next second, and one request at
  most is, also while nobody asks. Who has asked for nothing of a kind for a minute begins with one, however small the share. A limit of less than one request a minute for each node can be passed by that.
- *The seconds* of a tenant follow each other without a gap from its first request on, at each node by itself. So what is let in within some second that lies
  across two of them can be twice the limit. Over several seconds it is the limit. When a tenant begins at many nodes at the same moment, or suddenly asks for much more at all of them, each lets in up to the whole
  limit, or its part of what was left, until it has heard of the others, a second or two later.
- **What this does not do well:** a node cannot know that a tenant comes to it next. A tenant that asks for less than its limit, but moves between many nodes with many requests at a time, is told "later" for most of
  them at first. In a model (no measurement) of 100 nodes, a limit of 1000, and 50 requests at a time at any node, ten times a second, one in seven is let in at the first try. With a limit of about as many requests as there are nodes, single
  requests at any node get through half of the time. All these clients ask again, and it comes right within some seconds. Letting idle nodes give more away would let a tenant pass the limit many times over by asking all of them at once.
- A node that has not told for 3 s is not among them. In a cluster that is cut in two, each half gives the whole limit.
- (`HasShard`, another internal RPC of this service with the same rule for who may call it, is ADR-033 §3b's. So is `LetsGoOf`, by which a node says that it needs the log of a merged shard no more: ADR-034 §2b.)
- The numbers go over an internal RPC, `QuotaCounts` of this service, for which the certificate of a storage node is asked, as for the
  forwarding of audit events. It is only called while some tenant has a quota. The addresses are those of `KISEKI_MGMT_PEERS`, or, without a management
  listener, those of `KISEKI_FABRIC_PEERS` and else the hosts of the Raft peers with the data port. (Until rev 7 they were taken from a setting that only the tests had, and in a
  real cluster no node heard of any other.)

**Q5. What the client is told.** `QuotaExceeded` of `error-taxonomy.md` for capacity: permanent. A rate that is used up says "again
later".

| | capacity | rate |
|---|---|---|
| S3 | 507, code `QuotaExceeded` | 503, code `SlowDown`, `Retry-After: 1` |
| native, object verbs | `RESOURCE_EXHAUSTED` | `UNAVAILABLE` |
| native, POSIX verbs and mounts | `EDQUOT` | an answer of its own; the mount asks again |
| NFSv3, NFSv4 | `NFS3ERR_DQUOT`, `NFS4ERR_DQUOT` | `NFS3ERR_JUKEBOX`, `NFS4ERR_DELAY` |

- Nothing was done in any of these cases, but for one: an OPEN or CREATE over NFS that makes a file and gives it a size makes the file first. If the size is
  refused there is an empty file.
- Who may not write at all is told that, and not that there is no room, and only the first is on record then.
- **A rate never ends a `write`, `fsync` or `close` of a mount.** A mount gives up after asking for 30 s, and drops what it could not send. For what
  stores, the answer "over the rate" does not count into those 30 s: the server is there and says so. So does looking up where a file ends for a `write` that appends. All else ends after them with an error, and, as after a lost
  connection, a change may have been made. It asks after a pause of up to a second, up to five for a write of more than 64 KiB, as all of its data goes along each time, and not all mounts at the same moment. A `read` ends with `EIO` if none of its attempts was let in for
  30 s, as nothing in the kernel may wait longer for one (I-FUSE-3.1), and nothing is lost by that.
- **On record.** The specs name a quota among the denials that are recorded (`theorem.md`, `I-A7`). They are counted, as hints are (ADR-021
  §13): each time that a node writes its records, five times a second or more often, it leaves one for each principal, identity, namespace and operation that was refused,
  also for reads, with the outcome `over-quota` and the number. After 1024 of them the rest is counted for its tenant without
  saying who. No count is kept longer than that, so what a crash loses is among what is missing (I-NG7). With a record for each, a client that is held back could push out its tenant's history and take the room of others.
  For a tenant in backpressure mode each has its own, as all that such a tenant does. G63.
- *Upgrade:* all nodes **and all mounts** before the first quota. An older node cannot read a segment with that outcome. An older mount takes the
  answer to a used-up rate for a server that is away: it gives up after 30 s, and what it could not send is lost.

**Q6. Who sees what.** `GetTenantUsage` (C1 above) tells the tenant's admin what holds, who set it, and how much is used, in all and for
each bucket, the parts of uploads by themselves. A cluster admin sees the ceilings that cluster admins set, and not what a tenant uses or allows itself (I-T4, C1). For the
room on the disks they have the pools. A cluster admin who lowers a ceiling step by step could find out how much a tenant uses; each step is in the tenant's own audit log.
- `kiseki-admin quota show|set|clear`. The metrics have no tenant in them: `kiseki_quota_refused_total{what}`.

**What it costs, and what is left open.** Each write of a tenant that has a limit adds up the buckets of that tenant, which is two reads of the store for each, while no
other write of the same tenant is let in. Other tenants do not wait for that. A tenant with thousands of buckets will notice it; nothing was measured.
- A WRITE that comes while the file is being flushed can be told that there is no room if the flush takes longer than a second and little is left.
- A node that goes back to an older version of the server does not keep the sums. After the next upgrade they are wrong until they were counted anew, some minutes after the start.
- What a row was before is read by the hydrator of its shard, apart from the sums. That no two hydrators ever change the same row at once was not shown. If they
  do, the daily count finds it, and logs an error.

- A node without a data directory (`KISEKI_DATA_DIR`), which keeps everything in memory, records nothing and has no limits on operations. It says so when it starts.

- Ten calls that store and wait for the rate hold up everything on that mount, as ten that hang do (G59).
- A refusal of a rate can itself take up to 10 s when its record has no room, and for a tenant in backpressure mode it leaves a record of its own.

**Order of building:** capacity with Q1, Q2 and Q6 first, then the rates. Both are there since 2026-12-31. A rate for a bucket is refused (Q1).

### Amendment (2026-12-31): maintenance of the cluster (`I-O6`), rev 3

*ist before this:* `SetMaintenanceMode` changes two values in the memory of the node that was asked, and what they stop is a second creation of a namespace at that node. `kiseki-admin maintenance` and the button of the
console write a line into a list of events. `SetShardMaintenance` sets a flag that is read by the chunk server alone, for the bootstrap shard. Only `LogService.SetMaintenance` stops writes, for one shard. The
owner's decision (2026-12-30) is that in maintenance nothing begins by itself. Splits that begin by themselves (ADR-033 §3b) do not know of it, and merges (ADR-034 §4a) would begin *because* of it: whoever stops
the clients for a weekend makes every shard quiet. The rest of this section are architect defaults.
(Rev 1 was reviewed before it was built. It would have let the parts of open uploads be freed, made files with unstored data unreadable, and let the audit log fill its share of the disk. Rev 2 was reviewed too: a shard could be set in the middle of its split or merge, whose keys then went on without the setting, and maintenance of one shard would have stopped the freeing of all others.)

**W1. One replicated setting.** `SetMaintenance` is a command of the control plane: for the whole cluster, or for one shard, on or off. Its field of the snapshot is left out while nothing is set. It is new, so all nodes are upgraded before it is used first. *A shard that is reserved for a split or merge is refused*: try again when that is over. The setting
has no end of its own: an admin turns it off. It is for a cluster admin, goes to the leader of the control plane, and is on record before it takes effect (`I-A7`). `ControlService.SetMaintenanceMode` sets it for the cluster, `StorageAdminService.SetShardMaintenance` for a shard.
A cluster of one node has no control-plane Raft and answers `FAILED_PRECONDITION`; there an admin stops the clients.

**W2. What clients write is refused, on every node.** Each node has one mark for all of its shards. It follows this node's copy of the control plane.
- *Where:* every way in which a new write enters a log or is fanned out asks the mark, at the node that took the request, and refuses with `MaintenanceMode`. The question is in the layer of the log that seals names, through which every writer of a node goes. An entry that another node sends to the leader is not asked about again: that node has let it in. The gateway asks before it stores a chunk, so that a refused write
  leaves none behind. Before it takes a part of an upload it asks for the cluster only, since the shard is that of the finished object.
- *A node that has not confirmed its copy of the control plane for 60 seconds refuses too*, and so does one that has just started. That costs nothing: such a node already refuses every write whose rights it cannot judge (ADR-059 D7). So a minute after the setting is committed, no node takes a new write, also none
  that is cut off. A server without a control plane has nobody to hear from, and does not refuse.
- *What was taken before goes on into the log.* Intents take another way (`append_intents`), and it does not ask. *Data of files that a server holds unstored* (NFS `UNSTABLE`, a mount) is taken in at one place, which asks the mark for the shard of the file, and counts the change until it is held; storing it later does not ask. Otherwise nobody could read
  such a file until the maintenance ends, because a read stores first what is held (`I-V2`). The log knows such an entry: it is a `Create` that comes with a sequence of its own (`append_once`), which only the next version of a file does.
- The answer is retriable: 503 over S3, `DELAY` or `JUKEBOX` over NFS, `UNAVAILABLE` over the native API. An NFS client waits until the maintenance ends. A mount tries for 30 seconds and then reports an I/O error, as for every other refusal of this kind.
- *Exempt* are the shards of the cluster's own tenant: what is read in maintenance is recorded as always (`I-NG7`), and the audit log merges and removes its segments. Leases, read pins and the giving up of references are no writes of data and go on: whoever deleted something just before still gives its references up.

**W3. What does not begin.**
- Splits and merges, by themselves or by an admin's command: the control plane refuses `PrepareSplit` and `PrepareMerge`, also for a shard that is in maintenance alone. A namespace is not created while the cluster is, since that makes shards; the audit log's own is, on first use. The decider proposes nothing, and time in maintenance is not time in which a shard was quiet or busy.
- *No content of a tenant is freed while the cluster is in maintenance.* The reclaim fence is closed as by a retention hold (`I-C2b`). So the reclaim of chunks and small objects, the search for orphans and the removal of replaced objects wait, each free asks again, and what belongs to the audit log is freed all the same: it would reach its ceiling otherwise. *Maintenance of one shard does not close it*, or one shard would stop the freeing for all tenants; only the removal of its own replaced objects waits, since that is an entry in its log.
- The compaction of slabs, which asks before each slab that it stores, and the walk that seals data under a new epoch. A retirement of an old key waits with it. A node's own logs and snapshots are sealed anew all the same, since they are written all the same.
- Uploads that nobody goes on with are not dropped. *Their parts are kept as always*; only this asks for them again, and without it they would be freed as orphans soon after the maintenance. Its rounds count the time in maintenance as time in which the client went on, since it was refused.

*What goes on* (G65, amends `I-O6`): a split, merge or closing that has begun; repair of lost copies, since a cluster that loses a disk during maintenance must not wait with it; a drain, an eviction and the removal of a device, which an admin starts, often for this very
reason; the pruning of logs that every replica has applied, and their snapshots; thresholds, floors, watermarks and ages in the logs; the audit log with its ageing and its pipeline; keys and rights in the control plane. None of these is a write of a client, and none starts for pressure of writes.
*Limit:* the removal of a device on which there are copies that the cluster does not need any more ends when the fence opens, as under a hold.

**W4. When it is in force.** The answer to the command says that the control plane has it. A node applies it a moment later. `StorageAdminService.GetMaintenanceMode`, new, for a cluster admin and the on-call roles, reads a confirmed copy and gives the setting, the shards that are set, and what each node that is not evicted says to the internal `MarksMaintenance`:
whether its mark is as asked, whether writes that it took before are still on their way into a log, and how many bytes of files it holds unstored, of whatever shard. A write is counted before the mark is asked, so none slips in between. With maintenance of the cluster every write on its way counts; with that of one shard those that were taken before the last change, or the
other shards would never let it end. `kiseki-admin maintenance on` sets it and asks for up to 150 seconds (an NFS client's data that it did not commit are stored after up to 120), until every node says yes and none has writes left, and for the cluster also no unstored files. Otherwise it says what is left and where, and ends with an error; the setting stays. `maintenance off` shows what is still set, and is refused for a shard that is in no map. A node that does not answer takes no new write by then (W2), and the command says so. `maintenance show` asks once.
*Limit:* an entry whose client went away while its shard has no majority is not counted, and can still be committed when the majority is back; so can an intent. Both were taken before.

**W5. One shard.** `SetShardMaintenance` uses the same setting and the same mark, for a shard that is in a map or the bootstrap shard. So what W2 says of acknowledged and unstored data holds for it as well. The mark goes with the shard when a merge that had begun closes it. The chunk server's flag goes: it refused the fragments of one shard and no writes.
The audit record of it is in the trail of the shard's tenant.
`LogService.SetMaintenance` stays as it is and sets the flag of the shard's own log. *It differs:* acknowledged intents wait there until it is off, and with them the reads that have to see them, which for POSIX are those of the whole namespace. It is not what `kiseki-admin` uses.

**W6. The other ways to it.** `kiseki-admin maintenance on|off [--shard ID]` and `maintenance show` go over gRPC with the admin's certificate, as the other commands do. `POST /ui/api/ops/maintenance` goes, and so does the button: that endpoint takes no certificate. `kiseki-server maintenance on|off`, which prints a sentence, goes too.
`ClusterStatus` and `GetShard` say whether there is maintenance. `kiseki_cluster_maintenance` is 1 meanwhile, and `kiseki_shards_in_maintenance` counts the shards that are set.

**Limits.** Nothing ends it by itself; a metric is all that reminds. Clients that hold a lease or a lock keep it. It is not the quiet state that a copy of the disks needs: logs, snapshots and the audit log are still written.
Refused with the writes are changes of the rights of a file, and of the policy by which a namespace places its chunks: both are entries of a shard's log. A change of a tenant's or a bucket's rights is not.

### Amendment (2027-01-01): a keyserver asks what a node has under old system keys

ADR-003, "Destroying the key": before epochs of the system key are destroyed, each storage node has
to say itself that it needs none of them. `SystemKeysLeft` is how the keyserver asks.

- It is not an operator API. As `TenantRetention` it admits a keyserver's certificate and nobody else.
- A node answers for itself only: with its number, its own last count for the retirement that said yes or no,
  and how long ago that began. And it names the nodes that it knows, with the management addresses that it is configured with.
- It answers after it has applied all that the control plane had committed when it was asked. Else, or without
  a control plane, it gives an error, and then no key is destroyed.

The surface is 47 RPCs.

### Amendment (2027-01-02): one tool, and nothing that changes the storage over HTTP

*ist before this:* there were two tools. `kiseki-storage` spoke gRPC without TLS, and was in no release. `kiseki-admin` sent its older commands over HTTP with a token, and the node then called itself without TLS. So on a cluster with certificates neither could change a device, a pool, the tuning or a shard, and the audit log did not say who had asked for a drain or a repair.

- `kiseki-admin` has all of it, over gRPC with the admin's certificate. `kiseki-storage` is gone. So are the HTTP routes that split and merged shards, changed devices, made pools, and began and cancelled drains. What only reads over HTTP stays.
- `DrainNode` and `CancelDrain` are new, for a cluster admin, at the node that leads the control plane. M4 above has `DrainNode` as a stream of its progress. It is a single answer instead: a drain takes hours and does not depend on who watches it. `GET /admin/drains` shows how it stands.
- `RepairChunk`, `TriggerScrub`, `DrainNode` and `CancelDrain` are recorded before and after, in the name that is in the certificate. If that cannot be recorded, they are not done. A record says "outcome not known" when the control plane did not confirm a change, since it can still come into force.
- Drains are judged one at a time, so two at once cannot each count on the other's node (`I-N4`). What would change nothing is refused and not recorded: a drain of a node that drains, the end of one that does not, and either for a node that is out (`I-N1`).
- A cluster without certificates knows no callers. Who reaches its management port may drain a node, as they could change its devices and pools before. The HTTP route asked for the token there. Production refuses to start without TLS.
- Devices, pools, tuning, scrubs and repairs are those of the node that is asked. The tool takes one address for them, and says which node answered.
- `--no-tls` is for a cluster without certificates, and has to be written out. A node with TLS refuses such a caller in the handshake.

*Limits:* `SplitShard.pivot_key` and `TriggerScrub.pool_name` are in the messages and nothing acts on them, so the tool does not offer them. `ClusterStatus` has no command: `status` and `capacity` show more, over HTTP with the token. Tenants, projects, workloads and namespaces are still made over HTTP.

The surface is 49 RPCs.

### Amendment (2027-01-02): organizations, access requests, and the list of holds

*ist before this:* organizations, projects, workloads and one kind of namespace were in the memory of one node. They were gone after a restart, and the other nodes did not know them. They were made over HTTP with a token, so the audit log did not say by whom. Only the tags were kept by the cluster. No tool could make an access request or answer one, though refusals said to make one.

- **A tenant exists by its certificate** (G76). No path to data and no setting asks for a record of it, and none may. A record gives it a name in lists, and the tags that it starts with (`I-K9`).
- **`CreateOrganization`** is a command of the control plane: the id, which the server draws, the name and the tags, in one entry. So there are never tags without their organization, if it was made by this version. It is made at the leader only and is not forwarded: no node speaks for a person. A name has 1 to 128 bytes, no control characters and no space at either end, and is unique byte by byte. There are 4096 records at most. Both are judged when the entry is applied, so to change them is an upgrade of all nodes.
- *The name* is in clear in the control plane and its snapshot, as the id is. It is in no audit record, log or error.
- *No delete, no new name.* A record that is removed would stop nothing. What ends a tenant is the destruction of its key.
- *Reads* are answered by any node, with all that was committed when it was asked; a node that cannot catch up says so. `ListOrganizations` has a tenant with tags and no record too, without a name, so that no tag binds a tenant unseen.
- **`ListNamespaces` is new, and `CreateNamespace` of this service is gone**: it made a row in the memory of one node, and no bucket. The list is that of the replicated map. The tenant's admin sees its own, with the names of the buckets. A cluster admin sees ids only, with an approved request *that it made itself* and whose time is not over, and the tenant's trail has it first (`I-T4`, `I-A7`). `KISEKI_AUDIT_CROSS_TENANT_READ` opens nothing here.
- *Limit:* `GET /admin/composition/{id}` takes an approval too. It is asked with a token, which does not say who has it, so any cluster admin can use the approval there. The record in the tenant's trail has the id of the request and who made it.
- **`ListAccessRequests`**: a cluster admin sees what it asked for, a tenant's admin what its tenant is asked. `ApproveAccess` and `DenyAccess` tell an id of another tenant and one that does not exist apart no more (`I-T1`), and look at a copy that has caught up. Who asks and who answers is what the certificates say; over TLS the fields of the messages decide nothing.
- **`ListRetentionHolds`**, for a cluster admin: the holds that were set, and those that the HIPAA tag makes (ADR-010 §2), which cannot be released.
- *`CreateProject` and `CreateWorkload`* answer `UNIMPLEMENTED`. Nothing that a client sends names one (G53, G62); kept, they would look like a boundary.
- *A server without a control plane* keeps no organizations and answers `FAILED_PRECONDITION`. Its tenants work.
- The HTTP routes below `/admin/tenants` are gone. `kiseki-admin` has `tenant`, `access` and `retention-hold list`, over gRPC with the admin's certificate. `kiseki-client namespaces` is gone: the client's certificate does not reach the control plane (`I-Auth6`).

*Corrects above:* `dedup_policy` is no parameter of `CreateOrganization` ("Per-tenant tuning") and `workload.quota` none of `CreateWorkload` ("Per-workload tuning"). Both are refused.

*Upgrade:* all nodes before the first `CreateOrganization`. An older node stops its control plane at the entry, and at the new field of the snapshot, which is absent until then. Nothing issues the command by itself.

### Amendment (2027-01-02): the web page (W7)

*ist before this:* the page was on the metrics port, without TLS. It asked for a token, which a browser does not send by itself. Its script and its charts came from another server, over the internet. Cards for figures that nothing measures were always 0. A node counted itself twice, and was always healthy to itself.

**W7. Signing in is showing a certificate, and the page only shows.**
- *With TLS* the page has a listener of its own, `KISEKI_UI_ADDR`: TLS 1.3 with the node's certificate. The handshake asks for a certificate of the cluster's CA, and looks at the revocation list, as gRPC does. Cluster admins and the two roles of SREs get in, by the same rule as for the RPCs; everybody else gets 403, and the connection is closed. There is a limit on connections, and one on handshakes for each address, so that somebody who is refused cannot keep an admin out. There is no password, token or cookie. Unset, there is no page, and the node says so once in its log. On the metrics port `/ui` is then 404.
- *Without TLS* the page is on the metrics port under the rules for its token, and says at the top that the cluster has no certificates.
- *It changes nothing.* A panel gets what it shows from the handlers of the RPCs in the same process, with the identity of the caller, and only if the role of the caller may call them. One table names the RPCs of each panel, and what the panel reads besides. A test holds that none of the RPCs changes anything. For what can be done the page has the `kiseki-admin` command to copy.
- *Panels:* health, nodes and drains, devices and pools, shards, tenants and quotas, keys, audit, holds. The last four are for cluster admins only. Nothing in them is a tenant's own (`I-T4`, `I-A3`): no names of buckets, no records of a tenant, not how much of its quota it uses. The scope of a hold is shown only if it is an id. The audit record of a hold has no name either, and the names in old records are not shown.
- *No old value without a word.* Each panel says from which node it is and when it was read. What was committed is read from the node's own copy after it has caught up. If it cannot, or if only the leader knows, the panel says "not known" and has a link to the leader. What another node said has its age. A node that was not asked yet, does not answer, or gives no figures is shown as that, and never as well or as 0.
- *Nothing from elsewhere:* one script and one style sheet, both in the binary. The headers of every answer forbid everything else, as well as frames, forms, and keeping a copy. All text goes through one function that escapes it.

`ClusterStatus` is not used by it: some of what that answers is made up. What `kiseki-admin status`, `nodes`, `history` and `events` read over HTTP is now below `/admin/`, with the token as before; it was below `/ui/api/`.

*Limits:* how the other nodes are comes over plain HTTP from their metrics ports, so that network has to be trusted. The links from node to node expect the same port on each. A node reads its revocation list when it starts, as for gRPC. Who looked at the page is not in the audit log; it shows nothing of a tenant that would have to be.

### Amendment (2027-01-02): a node is added, and what is asked of other nodes

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 5, 6, 12, 13 and 16 of `specs/implementation/phase-32-order.md`). Until then: there is no call to add a node, a caller is bound to a voter (D32a), and each node sums quotas up from its own rows.

- **`NodeAdd` and `NodeAddCancel`** are for a cluster admin, and recorded before and after, like `DrainNode`. What they check and what follows is ADR-035, amendment of the same day.
- **A node's certificate is bound to one entry of the list of nodes** (`I-N8`), and no longer to one voter, for `SubmitControlCommand`, `ForwardAuditEvent` and the calls that follow their rule. Otherwise a node that does not vote could
  record nothing. An evicted or cancelled node is bound to none.
- **`I-T2`, the sum.** The leader of each shard tells the sums of its shard, and a gateway adds one number for each shard. Members are not added up, as that would count each row three times. Without a number for a shard what would grow is refused, as today
  when a term is not known.
- **Lists of shards** show all shards with their members, from the control plane, and the figures from each shard's leader.
