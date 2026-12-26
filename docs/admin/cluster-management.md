# Cluster Management

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

This guide covers day-to-day cluster operations: nodes, shards, pools,
devices, maintenance and upgrades. Each section gives **what ships
today** with real commands first, then marks the specified behaviour
that is **not built** or **not enforced**, citing the ADR or invariant.

Two operator CLIs ship:

- **`kiseki-admin`** — raw HTTP to the metrics port (default `:9090`).
  Global flags go **before** the subcommand: `--json` for
  machine-readable output and `--endpoint URL` (or `KISEKI_ENDPOINT`) to
  target a specific node. A trailing `--json` is silently ignored.
- **`kiseki-storage`** — gRPC client for `StorageAdminService`, which
  the server serves on its data-path port (`KISEKI_DATA_ADDR`, default
  `:9100`). The CLI's own default endpoint is `http://localhost:50051`,
  so always pass `--endpoint http://<node>:9100` (or set
  `KISEKI_STORAGE_ENDPOINT`).

> **Warning — `kiseki-admin` cannot authenticate.** Every route it calls
> (`/admin/*`, `/ui/*`) requires `Authorization: Bearer
> $KISEKI_ADMIN_TOKEN` unless the server sets
> `KISEKI_ADMIN_AUTH_DISABLED=true`, but the CLI sends no
> `Authorization` header and reads no token variable
> (`kiseki-server/src/bin/kiseki_admin.rs` `http_get` / `http_post`).
> Against a node with `KISEKI_ADMIN_TOKEN` set, every verb fails with
> `HTTP 401: missing Authorization: Bearer header`; with neither variable
> set the server answers 503. Disabling auth to make the CLI work leaves
> the admin API open to anyone who can reach port 9090. On an
> authenticated node, call the same routes with
> `curl -fsS -H "Authorization: Bearer $KISEKI_ADMIN_TOKEN" http://node1:9090/admin/...`.
> `kiseki-storage` (gRPC on 9100) is not behind this middleware.

`kiseki-server` itself has `status`, `pool list`, `device list`,
`shard list` and `maintenance on|off` subcommands, but they are
placeholders that print a message and do nothing. Do not use them.

```bash
kiseki-admin --version
kiseki-admin status                       # cluster summary
kiseki-admin --json nodes | jq            # all nodes, JSON output
kiseki-admin --endpoint http://node2:9090 status
kiseki-storage --endpoint http://node1:9100 cluster status
```

## Tenant management

The `kiseki-admin tenant` family talks to the in-process tenant store
shared with `ControlService`. Reads work over HTTP; writes beyond
`create-org` require the gRPC `ControlService` (see
`docs/api/grpc.md`).

```bash
kiseki-admin tenant list                  # orgs
kiseki-admin tenant list --type project --access-request <request-id>
kiseki-admin tenant list --type workload --access-request <request-id>
kiseki-admin tenant list --type namespace --access-request <request-id>
kiseki-admin tenant create-org "Acme Corp"
kiseki-admin tenant create-project <org-id> "ml-research"
kiseki-admin tenant create-workload <project-id> "trainer"
kiseki-admin tenant create-namespace <workload-id> "ns-a"
kiseki-admin tenant describe <id> [--access-request <request-id>]
                                          # auto-detects org/project/workload/namespace
kiseki-admin tenant delete <id> [--yes]    # requires typed-id confirmation
```

Projects, workloads and namespaces are the tenant's. Reading them needs an
access request the tenant's admin approved, and each read is recorded in the
tenant's audit trail
([REST API](../api/rest.md#reads-of-a-tenants-data)).

Create verbs hit `POST /admin/tenants/{projects,workloads,namespaces}`.
`tenant describe` resolves the id against each store in order and
returns the matching record. `tenant delete` is currently HTTP-side
501 (the gRPC ControlService is the canonical lifecycle source) — the
CLI surface is in place so a future delete endpoint becomes a one-line
change.

## Snapshots (ADR-016)

```bash
kiseki-admin snapshot create [--note "pre-upgrade"]
kiseki-admin snapshot list
kiseki-admin snapshot restore <snapshot-id>
```

Backups are only available when `KISEKI_BACKUP_BACKEND=fs|s3` is set
on the target node; otherwise the CLI receives `503 Service Unavailable`
with a message naming the missing env var.

> **Warning — snapshots contain no data.** `snapshot create` builds the
> archive from an empty shard list and `snapshot restore` applies
> nothing to the running cluster. A "pre-upgrade" snapshot cannot roll
> an upgrade back. See [Backup & Recovery](backup-recovery.md).

## Drain (ADR-035 §5)

```bash
kiseki-admin drain 3                       # request drain on node-id 3
kiseki-admin drain status                  # show all active drains
kiseki-admin drain cancel 3
```

**A drain request is refused today** (`409`, GH #342). Shard migration
and Raft voter replacement have no production caller (`execute_drain` /
`drive_voter_replacements`; no production `RaftMembershipAdapter`), so
a drain would move nothing, and the server says so rather than mark the
node `Draining`. No drain is recorded, no traffic is steered and no
pNFS layout is recalled. `drain status` lists nothing.

The refusal replaces two older behaviours. Where nodes were registered
with the drain orchestrator (tests only), a drain returned `202
Accepted` with `"not_performed": ["shard_migration",
"raft_voter_replacement"]`. On the shipped server, which registers no
nodes with it, every drain already failed with `unknown node`. See
[`2026-12-15-drain-migrates-no-shards.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-drain-migrates-no-shards.md).

## Key rotation (ADR-007)

```bash
kiseki-admin keys status                   # current epoch + history
kiseki-admin keys rotate                   # refused (#367)
kiseki-admin keys shred <tenant-id> [--yes]
```

`keys shred` is refused without contacting a server (D26a-iii,
2026-12-19). It used to record a `KeyDestruction` audit event and
destroy nothing. See [Key Management](key-management.md#crypto-shred)
for where crypto-shred actually runs.

## Config show

Inspect runtime env-var knobs per node. Useful for debugging
configuration drift across a fleet.

```bash
kiseki-admin config show                   # local node
kiseki-admin config show --node 2          # peer node 2 (via /cluster/info)
kiseki-admin config show --all             # every peer
```

---

## Node management

Kiseki uses Raft consensus groups for metadata and log replication.
Membership is fixed by `KISEKI_RAFT_PEERS` at start-up; there is no
operator command to add or remove a voter.

### Adding a node

**What ships:** start `kiseki-server` with a unique `KISEKI_NODE_ID` and
a `KISEKI_RAFT_PEERS` list that includes it, and restart the existing
nodes with the same list. There is no `node add` command (the
`kiseki-server node add` form shown in earlier versions of this page
does not exist).

**Not in production.** Under the production profile, a node that was there
before refuses to start with the longer list: the audit group's members are fixed
at the first start, and the node compares them with the list. In dev and test it
warns.

What was stored before stays where it is, in the form it has: from the
sixth node on, new chunks are stored as EC 4+2, older ones keep their three
whole copies. Nothing is moved to the new node. Restart the nodes one after
the other, and finish the round: a node that still has the shorter list
cannot reach the new one, and so finds one piece less of some chunks.

The new node keeps chunk data for the others from then on. It does not join
the existing shards, so it answers S3 and NFS requests with 503. Send clients
to the nodes that were there before.

**Specified, not enforced — learner catch-up (I-SF3):** a new member
must catch up to the leader's committed index as a learner before
being promoted to voter, and the old voter stays in membership until
then. The rule is proven but has no production caller; see B4 in
[`2026-12-11-proven-rules-not-enforced.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-11-proven-rules-not-enforced.md).
Add one node at a time and watch `kiseki-admin shards` until every shard
reports a leader before adding the next.

### A node that lost its disk

Start the node again with an empty data directory, under the same id and with
the same configuration. The others notice that its disk is another one, take
the old member out of each Raft group, and take the node in again once it has
caught up. Until then it does not vote, and what it says does not count.
`kiseki-admin shards` shows when it is a voter again.

- **Wait for it before you stop another node.** In a 3-node cluster every
  write needs both other nodes until then.
- **Empty the whole data directory, not a part of it.** If the log of one group
  is gone and the rest is there, the node refuses to start and names the
  directory.
- **If half of a group's voters or more lost their disks at the same time**, the
  group stays closed. Kiseki does not go on without them by itself, because
  acknowledged writes may be on them only. There is no command for it yet.

The first start of a new cluster needs all of its nodes: a group begins only when
every member has said that it does not have the group. Later starts need a
majority.

### Removing a node

**What ships:** nothing. `kiseki-admin drain <node-id>` is refused (see
[Drain](#drain-adr-035-5)), nothing migrates the node's shards or
replaces its Raft voter slots, and there is no `node remove` command.

**Specified, not built:** an orderly removal that adds a learner on a
target, promotes it, and demotes the source for every shard on the node
(ADR-035). Until it ships, removing a node means a planned
`KISEKI_RAFT_PEERS` change with a full restart, and the node's
chunk fragments are re-created only by the cross-node scrub (every
600 s, multi-node clusters only) from surviving replicas.

### Cluster sizing

- **Minimum**: 3 nodes (Raft requires a majority quorum; 2-of-3 for
  writes).
- **Recommended**: 5+ nodes for production. Tolerates 2 simultaneous
  node failures.
- **Key manager**: runs in-process on every storage node today. A
  dedicated 3-5 node key-manager cluster at least as available as the
  log (I-K12) is **specified, not built** — see
  [Key Management](key-management.md#system-key-manager).

---

## Shard management

Shards are the smallest unit of totally-ordered deltas, backed by one
Raft group.

### Viewing shard status

```bash
kiseki-admin shards                                        # per-shard leader map
kiseki-storage --endpoint http://node1:9100 shards list [--tenant <id>]
kiseki-storage --endpoint http://node1:9100 shards get <shard-id>
```

### Shard split

**What ships:** manual split only.

```bash
kiseki-admin shard split <shard-id> [--pivot <64-hex-char key>]   # via HTTP → gRPC
kiseki-storage --endpoint http://node1:9100 shards split <shard-id>
kiseki-storage --endpoint http://node1:9100 shards merge <left> <right>
```

Without `--pivot` the split point is the midpoint of the shard's key
range. The gRPC handler forwards to the shard leader. `--pivot` is
forwarded but not yet used: the split point is always the midpoint.

In a cluster a shard is split while clients read and write it (ADR-033
§3a). For the moment of the change, writes to the upper half of the keys
wait; a client may get a 503 and has to try again, as for any 503. The
command returns when the split is made. `ABORTED` means that it was given
up and nothing has changed. `DEADLINE_EXCEEDED` (after 18 s) means that it
goes on; `shards list` shows the new shard once it is made. Not split:

- the bootstrap shard, and any shard that is in no namespace;
- on a single node, a shard that has data (GH #223);
- a shard in maintenance.

**`shards merge` is refused** (`FAILED_PRECONDITION`, GH #338).

**Specified, not built — automatic split (I-L6):** a hard ceiling on
delta count, byte size or write throughput forces a split, while
writes continue (I-O1). The planner exists
(`kiseki-log/src/auto_split.rs`: `check_split`, `plan_split`,
`execute_split`) but has no production caller, so a shard never splits
on its own. Watch shard growth yourself; note that
`kiseki_shard_delta_count` is not populated (see
[Monitoring](monitoring.md#registered-metrics)).

### Shard maintenance mode

**What ships:**

```bash
kiseki-storage --endpoint http://node1:9100 shards maintenance <shard-id> on
kiseki-storage --endpoint http://node1:9100 shards maintenance <shard-id> off
```

This RPC accepts only the bootstrap shard (any other id returns
`NotFound`), flips a **node-local** flag that is not replicated
(`committed_at_log_index` is always 0), and that flag is consulted only
by the cross-node chunk server when a peer pushes a fragment to this
node. It does **not** put the shard's log into the `Maintenance` state,
so client writes through the gateways continue.

The log does reject `AppendDelta` with a retriable `MaintenanceMode`
error when a shard's state is `Maintenance` (I-O6), but no operator CLI
sets that state; it is reachable only through the `LogService`
`SetMaintenance` gRPC call.

Both calls, and `ControlService.SetMaintenanceMode`, are recorded in the
audit log before they take effect, and refused with `UNAVAILABLE` if they
cannot be (I-A7).

### Cross-shard operations

Cross-shard rename returns `EXDEV` (I-L8). Shards are independent
consensus domains with no two-phase commit. Applications must handle
cross-shard moves via copy + delete.

---

## Pool management

Affinity pools are groups of storage devices sharing a device class.
Pools are the unit of capacity management and durability policy.
All pool verbs below are `kiseki-storage --endpoint http://<node>:9100 …`.

### Viewing pools

```bash
kiseki-storage --endpoint http://node1:9100 pools list
kiseki-storage --endpoint http://node1:9100 pools get fast-nvme
kiseki-storage --endpoint http://node1:9100 pools status fast-nvme
```

### Creating a pool

```bash
kiseki-storage --endpoint http://node1:9100 pools create fast-nvme \
  --class nvme --durability erasure_coding --data-shards 4 --parity-shards 2
# or: --durability replication --copies 3
```

**Important**: EC parameters are immutable per pool after creation
(I-C6).

### Setting pool durability

```bash
kiseki-storage --endpoint http://node1:9100 pools set-durability fast-nvme \
  --durability erasure_coding --data-shards 4 --parity-shards 2
```

**What ships:** the RPC rejects any pool that already holds data
(`FailedPrecondition`); it only changes an empty pool. Re-encoding
existing chunks (`ReencodePool`) is **specified, not built**.

### Rebalancing a pool

```bash
kiseki-storage --endpoint http://node1:9100 pools rebalance fast-nvme [--throughput <mb/s>]
kiseki-admin pool rebalance <pool>        # HTTP equivalent
```

**What ships:** the RPC records a rebalance id and returns it. No
rebalance worker exists (`storage_admin.rs`: "Real rebalance worker
isn't implemented"), so no data moves. There is no cancel-rebalance
command. Recorded in §2 of
[`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

### Devices and evacuation

```bash
kiseki-storage --endpoint http://node1:9100 devices list [--pool <name>]
kiseki-storage --endpoint http://node1:9100 devices get <device-id>
kiseki-storage --endpoint http://node1:9100 devices add <pool> <device-id> [--capacity <bytes>] [--class <kind>]
kiseki-storage --endpoint http://node1:9100 device-health [--device <id>]
```

> **Warning — device removal is unguarded and evacuation moves no data.**
>
> - `devices evacuate <device-id>` (and `kiseki-admin device evacuate`)
>   checks the device exists, registers an evacuation id with zero
>   progress, and returns. No worker copies chunks off the device.
>   `devices cancel-evacuation <id>` only deletes that registration.
> - `devices remove <device-id>` (and `kiseki-admin device remove`)
>   strips the device from its pool **immediately, whatever its state**.
>   I-D5 says removal must be rejected unless the device is `Removed`
>   after evacuation; that guard is not enforced (B1 in
>   [`2026-12-11-proven-rules-not-enforced.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-11-proven-rules-not-enforced.md),
>   ADR-050). Removing a device that holds the only copy of a chunk
>   loses that chunk.
> - Automatic evacuation on SMART wear (> 90 % SSD, > 100 bad sectors
>   HDD, I-D3) is **not wired**: the predicate exists but has no caller.
>
> Before removing a device on a multi-node cluster, confirm with
> `kiseki-storage … repairs list` and a scrub
> (`kiseki-storage … scrub`) that its chunks have replicas elsewhere.

Specified device lifecycle: `DeviceState` in
`specs/architecture/data-models/chunk.rs`. **No device state changes in
production today**: every device stays `Healthy` (ADR-050 is unbuilt).
Node states (`Active`, `Degraded`, `Failed`, `Draining`, `Evicted`)
likewise never change: no component sets `Degraded` or `Failed`, and
drain is refused.

### Pool capacity thresholds

```bash
kiseki-storage --endpoint http://node1:9100 pools set-thresholds fast-nvme \
  [--warn N] [--critical N] [--readonly N] [--target N]
kiseki-admin pool set-threshold <pool> --warning N --critical N --readonly N
```

**What ships (checked):** the chunk store rejects a write with
`PoolFull` (→ ENOSPC / HTTP 507) when the pool has fewer free bytes
than the write needs (`has_capacity`). Whether the write path applies
the percentage states below was **not verified** for this page.

**Specified (I-C5)** — thresholds by device class, to account for
SSD/NVMe GC pressure at high fill levels:

| State | NVMe/SSD | HDD | Behavior |
|-------|----------|-----|----------|
| Healthy | 0-75% | 0-85% | Normal writes |
| Warning | 75-85% | 85-92% | Log warning, emit telemetry |
| Critical | 85-92% | 92-97% | Reject new placements |
| ReadOnly | 92-97% | 97-99% | In-flight writes drain, no new writes |
| Full | 97-100% | 99-100% | ENOSPC to clients |

Pool redirection stays within the same device class only.

---

## Maintenance mode

> **Warning — cluster-wide maintenance mode does not stop writes.**
> `kiseki-admin maintenance on`, the dashboard toggle and
> `POST /ui/api/ops/maintenance` only record an `admin` event and
> return `{"status": "ok"}`. Writes, compaction, GC and splits all
> continue. `kiseki-server maintenance on` is a placeholder that prints
> a message. Recorded in §2 of
> [`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

To actually quiesce writes today, stop client traffic at the source
(unmount FUSE clients, stop S3/NFS clients, or firewall the gateway
ports).

**Specified, not built (I-O6):** cluster-wide or per-shard
maintenance makes the cluster read-only:

- All write commands are rejected with a retriable `MaintenanceMode`
  error; clients retry after maintenance ends.
- Reads continue.
- In-progress compaction and GC complete their current run; new shard
  splits, compaction and GC triggers from write pressure are
  suppressed.
- Maintenance mode is the prerequisite for schema migration, an inline
  threshold increase, and full cluster re-encryption.

---

## Schema migration on upgrade

Kiseki uses versioned on-disk formats; the superblock on each data
device carries a format version (ADR-029). This page has not verified
the migration path that consumes it.

Because maintenance mode does not stop writes (above), a schema-changing
upgrade must be done with **all nodes stopped**:

1. **Read the release notes** for migration requirements. Not every
   release requires migration.
2. **Stop client traffic** at the source (maintenance mode will not do
   it).
3. **Take a cold copy** of each node's stores — the snapshot command
   captures no data. See
   [Backup & Recovery](backup-recovery.md#manual-cold-copy-the-only-backup-that-captures-data).
4. **Stop all nodes** in the cluster.
5. **Upgrade the binaries** on all nodes (`kiseki-server`, and
   `kiseki-admin`, `kiseki-storage`, `kiseki-client` where installed).
6. **Start nodes one at a time** and read each node's log before
   starting the next. A boot that would move a tier store refuses to
   start with an `ADR-049 I-CP-Move tripped` error — see the
   [ADR-049 migration runbook](../operations/adr-049-migration-runbook.md).
7. **Verify** with `kiseki-admin status`, `kiseki-admin shards` and the
   node logs.
8. **Resume client traffic.**

### Rolling upgrades

For releases that do not change the on-disk format:

1. Drain is refused today (see [Drain](#drain-adr-035-5)), so clients
   are not steered away first: expect their requests to that node to
   fail over while it is down.
2. Stop the node.
3. Upgrade the binary.
4. Start the node.
5. Wait until `kiseki-admin shards` shows a leader for every shard and
   the node's log shows it serving.
6. Repeat for the next node.

Only one node may be down at a time on a 3-node cluster, or quorum is
lost.
