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

> **Authentication.** Every route that `kiseki-admin` calls (`/admin/*`,
> `/ui/*`) needs the admin token. Set `KISEKI_ADMIN_TOKEN` to the server's
> value where you run it. There is no option for the token, as other users
> of the machine can see a command's options. HTTP 401 means that no token
> was sent, 403 that it is not the server's, 503 that the server has none
> configured. The connection is plain HTTP, so the token can be read on the
> way: use a trusted network or a tunnel. Do not set
> `KISEKI_ADMIN_AUTH_DISABLED=true` outside development: it opens the admin
> API to anyone who can reach port 9090.
> `kiseki-storage` (gRPC on 9100) is not behind this check.

`kiseki-server` itself has `status`, `pool list`, `device list`
and `shard list` subcommands, but they are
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

A drain takes a node out of the cluster for good, alive or dead:

1. It is refused (`409`) if too few nodes would be left: 3 that do not drain in a
   cluster of 3 to 5 nodes, 6 from 6 nodes on. So a cluster of exactly 3 or 6
   nodes needs one more first, and a production cluster cannot take one yet
   (see [Adding a node](#adding-a-node)).
2. In every shard another node that has caught up takes the node's place as a
   voter, and then the node is removed from the shard. A shard keeps at least 3
   voters all the time. One shard does so at a time, or in a cluster of 20 nodes
   and more one for each ten nodes that stay; the others wait. A shard that does
   not get on for a minute lets the others go first.
3. The chunks that have a copy or fragment on the node get it on other nodes.
4. The node becomes `Evicted`. If it is running, its process ends.

`drain status` shows `Draining` and `Evicted` nodes. A drain that moves
nothing for 30 minutes (`KISEKI_DRAIN_TIMEOUT_SECS`) is given up, and what it
has moved stays moved. `drain cancel` does the same at once. Clients can use the
node all the time. In the shards that it is about to leave it keeps no writes
of its own for a moment; after a drain that was given up it does so again within seconds.

While you upgrade a cluster node by node, begin and cancel no drain before all
servers have the same version. If a server of a version before 2027-01-01 has given up a
drain, one that has been upgraded serves clients again, but it takes no part in
keeping new writes of the shards concerned until it is drained once more and that
drain is cancelled.

### Forcing a dead node out

A dead node leaves a shard without any loss if all the shard's other voters
answer and none of them has lost writes. If one is away too, or came back from a
power loss and is not complete yet, the drain waits. It can wait for ever, and
the shard may refuse reads that need the latest write, and deletes, meanwhile.

If the other node cannot be brought back, two cluster admins can force the dead
one out. **Writes that clients were told are safe can be lost by this**: those
that only the dead node and the missing ones have.

```bash
kiseki-admin drain 3
kiseki-admin drain force 3 --reason "mainboard burnt, no spare"
kiseki-admin drain force status            # anybody who may read the cluster's state
kiseki-admin drain force approve 118       # another cluster admin
kiseki-admin drain force refuse 118
```

- The commands take `--control HOST:PORT[,...]`, `--ca`, `--cert` and `--key`.
  The certificate has `OU=admin` and says who you are. Without TLS they are
  refused. The one who asks cannot approve; names that differ only in upper and
  lower case or in spaces are the same person.
- The request shows, for each shard, which voters may have lost writes and which
  do not answer. The other admin sees this before the question. If more is known
  to be missing by then, the approval is refused and somebody has to ask again.
  Each shard is looked at once more before anything of it is given up.
- A request that nobody answers ends after an hour. An approval holds for an
  hour. Any cluster admin can refuse, also after an approval, and cancelling the
  drain ends the request. What was given up by then does not come back.
- Each shard takes 35 to 40 seconds, and up to about 35 more if a node that is
  away does not refuse connections but swallows them. Writes go on if they went
  on before.
- It is refused if the clocks of the nodes that answer differ by more than 20
  seconds; the log names the node.
- A shard without a leader, or without a majority of voters that answer, cannot
  be helped by this. The request lists it, also if its leader did not answer in
  time; then ask again.
- The request, the answer and each removal that can lose something are in the
  audit log before anything is done, with both names and the reason, and so is how
  each removal ended. "Not finished" means that the writes may be lost and the node
  is not out yet; it is tried again while the approval holds. The trail of the
  tenant whose shard it is says what happened, without the names and the reason.
- The evicted node keeps its seat in the control plane's own group. Do not take
  out so many nodes that this group has no majority.

## Key rotation (ADR-007)

```bash
kiseki-admin keys status                   # the epochs this node holds
kiseki-admin keys rotate --reason TEXT     # a new epoch, on the keyserver
kiseki-admin keys retire --up-to EPOCH --reason TEXT   # seal old chunks again
kiseki-admin keys destroy --retirement ID --reason TEXT   # then destroy the old keys, for good
kiseki-admin keys shred <tenant-id> [--yes] [--without-hold-check --reason TEXT]
kiseki-admin retention-hold set <hold-id> bucket <bucket> --reason TEXT
kiseki-admin retention-hold release <hold-id>
```

`keys shred` is the tenant admin's, and is refused while a namespace with a GDPR or revFADP
tag is under no retention hold. HIPAA makes [a hold of its own](key-management.md#what-hipaa-keeps). See
[Key Management](key-management.md#crypto-shred).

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
A cluster's nodes are those in `KISEKI_RAFT_PEERS`. A [drain](#drain-adr-035-5)
takes one out of all shards.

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

**Learner catch-up (I-SF3):** in a drain, and when [votes move](#votes-that-leave-slow-disks),
a learner gets a vote only once it has all that is committed, and the old voter keeps its vote until then.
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

Drain it: see [Drain](#drain-adr-035-5). That moves its voter slots and its
chunks. If the node is dead and another one is missing as well, see
[Forcing a dead node out](#forcing-a-dead-node-out).

Leave it in `KISEKI_RAFT_PEERS`. The members of the audit log's group are fixed
at the first start, and a production node whose list differs from them does not
start.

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

### A bucket that begins with several shards

A bucket that a client makes over S3 has one shard, and all its writes go through that shard's leader. It gets more by itself when it is large or busy. If a load is known beforehand, the tenant's admin can make the bucket with
several shards. First a cluster admin allows it to the tenant, and then the tenant's admin asks:

```bash
kiseki-admin shards bounds <tenant-id> min=1 max=12      # as a cluster admin
kiseki-admin bucket make trials shards=6 keep            # as the tenant's admin
kiseki-admin rights set trials rights.txt                # nobody can use it before that
```

- In a bucket with several shards a rename between two of them fails (`EXDEV`). Do not mount it as a file system.
- Without `keep` the cluster merges the shards again if they stay quiet.
- Buckets cannot be deleted, and each shard is a Raft group on every node. It is refused if the tenant would have more than 128 shards, or the cluster more than 192. All shards count, also those of buckets with one. If it is the cluster
  that has too many, the log of the node that leads the control plane has the numbers.
- Every node has to answer and to have room, or nothing is made. The answer names the nodes that are in the way. A node that is no voter of the control plane does not count if it was already silent an hour before.
- Three nodes have to take shards, or all if there are fewer. With three nodes of which one drains, nothing is made.
- One bucket is made at a time. If a shard of one gets no leader, the next waits for 30 seconds.
- If a node dies in the seconds after it was chosen to lead a shard, that shard takes no writes until the node is back. The command says which shards have no leader after 30 seconds.

A cluster admin can make a bucket for a tenant with `kiseki-admin topology namespace-create --shards`, with 64 shards at most.

### Shard split

A cluster splits large and busy shards by itself (below). You can also split one by hand:

```bash
kiseki-admin shard split <shard-id> [--pivot <64-hex-char key>]   # via HTTP → gRPC
kiseki-storage --endpoint http://node1:9100 shards split <shard-id>
kiseki-storage --endpoint http://node1:9100 shards merge <left> <right>
```

Without `--pivot` the split point is the midpoint of the shard's key
range. Any node can be asked. `--pivot` is
passed on but not yet used: the split point is always the midpoint.

In a cluster a shard is split while clients read and write it (ADR-033
§3a). For the moment of the change, writes to the upper half of the keys
wait; a client may get a 503 and has to try again, as for any 503. The
command returns when the split is made. `ABORTED` means that it was given
up and nothing has changed. `DEADLINE_EXCEEDED` (after 18 s) means that it
goes on; `shards list` shows the new shard once it is made. Not split:

- the bootstrap shard, and any shard that is in no namespace;
- on a single node, a shard that has data (GH #223);
- a shard in maintenance.

#### Shard merge

`shards merge` takes two shards whose keys are next to each other, in either order. The one with the higher keys gets the other's (ADR-034 §2a), while clients read and write.
For a moment writes to the lower half of the keys wait. It is refused if the bucket would then have fewer than three shards for every two nodes, and while
one of the two is being split or merged. Upgrade all nodes before the first merge.

The other shard has no keys then, but its log is still needed for a while: by a node that has not read it to its end, or by a read pin. Once a minute the
node that leads the control plane asks all nodes. When none needs it, the shard is closed: its Raft group ends on every node, and its files are deleted. That is in the
audit log. A node that is down may need it, so nothing is closed until it is back or evicted. `kiseki_merged_shards_open` says how many wait.

#### Splits that begin by themselves

The node that leads the control plane looks at all shards once a minute (I-L6, I-L11; ADR-033 §3b). It splits a shard that

- has a million objects, or 10 GiB in objects of at most 64 KiB, or takes 8 MiB a second into its log over 10 minutes; or
- belongs to a bucket with at least 100000 objects that has fewer than three shards for every two nodes.

`kiseki-admin shards limits` changes these numbers, and `kiseki-admin shards by-itself off` stops it ([CLI](../api/cli.md#shards--forwarding)).
`KISEKI_SHARDS_BY_ITSELF=off` keeps one node from beginning any when it leads. Each split is in the audit log, with what it was for.

It does not split a shard by itself, and says so in the log and in `kiseki_shards_not_split{reason}`, if

| `reason` | Meaning | What to do |
|---|---|---|
| `file_system` | The bucket is used as a file system: it had a directory, a rename, or a file written again in place. In a bucket with several shards some renames fail (`EXDEV`). | Split it by hand if you accept that. Otherwise nothing: it goes on working, but the shard grows. |
| `node` | A node's system disk is above its soft limit, a node did not answer, or it has an older version. The log names it. | Repair, upgrade or evict that node. |
| `voter_drains` | A voter of the shard drains. | Wait for the drain. |
| `votes_move` | The shard has a voter too many, which [gives up its vote](#votes-that-leave-slow-disks) first. | |
| `maintenance` | The shard is in maintenance. | |
| `waits` | A split of it was given up, for example because a node could not open the new shard. It is tried again after 2 hours, then twice as long each time, up to 24. The log names the reason at the time. | Remove the reason, or split it by hand. |
| `too_large` | More than four million objects: the reads of the bucket would stop for half a minute. | Split it by hand when it suits. |
| `shards_of_namespace`, `shards_of_tenant`, `shards_of_cluster` | The bucket has 64 shards; or, for a split because of the nodes, the tenant has 128 or the cluster 256 (no tenant counts for more than 128). | |
| `no_leader` | The shard has no leader. | |

After a split both halves are left alone for as long before they are split because of their writes: one name that is written all the time makes one half as
busy as the whole was. Spread such writes over more names.

A node that leads for the first time in a while begins nothing for 10 minutes. No split begins, not even by hand, while a node that answers cannot open
the new shard, for example because its disk is full: it is given up after 30 seconds. `kiseki_shard_splits_stuck` above 0 means that a split or merge has been
reserved for more than 10 minutes and is neither made nor given up: look for a shard without a majority.

A cluster of one node splits nothing by itself, and the bootstrap shard and the shards of the cluster's own audit records are left alone.

#### Merges that begin by themselves

The same node merges two shards that are next to each other (I-L13; ADR-034 §4a) if for 24 hours without a break

- both together had fewer than a quarter of the objects, of the bytes and of the writes for which a shard is split;
- the bucket would have three shards for every two nodes without one of them. That also holds for a bucket with few objects: one that was made with nine shards on three nodes keeps five.

`kiseki-admin shards merges` changes the quarter and the hours, and `shards by-itself off` stops merges with the splits. The tenant's admin can keep the shards of a bucket with
`kiseki-admin shards keep <bucket> on` ([CLI](../api/cli.md#shards--forwarding)). Each merge is in the audit log.

There is one at a time in the whole cluster, and the next one waits until the emptied shard is closed on every node. After a split nothing of that bucket is merged for a week.
`kiseki_shards_not_merged{reason}` says how many pairs are held back, and by what. If it lasts for a week the log of the node that leads the control plane has a line on the pair once a day, with the reason and the nodes that are against it.

| `reason` | Meaning | What to do |
|---|---|---|
| `another` | A split or merge is on its way, or a shard still takes over counts. | Nothing. |
| `not_closed` | A shard that was merged is still open (`kiseki_merged_shards_open`): a node that is away may need its log. A shard that was merged before clusters closed them stays open for ever, and stops merges that begin by themselves. One that is open for a day is named in the log of the node that leads the control plane, once a day, with what keeps it open. | Bring the node back, or evict it. |
| `too_large` | The lower one has more than 100000 objects or chunks. The reads of the bucket would stop for about half a second or more. | Merge it by hand when it suits. |
| `file_system` | The bucket is used as a file system. Its renames would work between the two, and fail again after the next split. | Merge it by hand if you accept that. |
| `voter_drains` | A voter of one of the two drains. | Wait for the drain. |
| `no_leader` | One of the two has no leader, or it does not say how far its log has come. | |
| `leader` | The node that leads one of the two has not seen them quiet for as long, for example because it was restarted. | Nothing: it takes the hours again. |
| `turn` | The nodes are asked about 16 pairs a minute, and were not asked about this one yet. | Nothing. |
| `refused` | The control plane refused the merge less than an hour ago; its log says why. | Nothing: it is tried again after the hour. |
| `audit` | The audit log does not take the request, and nothing begins that is not on record. | See to the audit log. |
| `node` | A node's system disk is above its soft limit, a node has not read the logs of both shards to their ends, has an older version, or did not answer. | Repair, upgrade or evict that node; the daily line names it. |
| `deltas` | Small objects are kept out of the shard's log at the moment, so its bytes say little, and it has too many entries to be called quiet. | Look why: usually a system disk is nearly full ([capacity](../operations/capacity.md#dynamic-inline-threshold-adr-030)). |

#### Votes that leave slow disks

If the nodes have different disks, the cluster moves votes by itself (I-SF4; ADR-030). A write is committed when a majority of a shard's voters has it on disk, and its leader is one
of them. So each shard gets a majority of voters, and a leader, whose logs are on fast disks. No data moves, as every node has every shard; clients go on meanwhile. The leader gives a fast
node a vote, then takes that of a slow one. So a shard has one voter more for a short time, and never one less. If no disk of the cluster rotates, or all do, nothing moves.

A node asks the kernel whether a disk behind `KISEKI_DATA_DIR` rotates. Virtual disks often say that they do: set `KISEKI_SYSTEM_DISK_KIND` to `fast` or `slow` there
([configuration](configuration.md)). How much faster a cluster gets by this has not been measured.

After a change a shard is left alone for 2 hours, then 4, up to 24, and one shard at a time changes its voters, or one for every ten nodes. A node takes part once it has run for 2 hours.
Each change is in the audit log before it is made, and again with what came of it. `kiseki-admin shards by-itself off` stops it with the splits and merges, and so does
[maintenance](#maintenance-mode). `KISEKI_SHARDS_BY_ITSELF=off` on one node keeps votes from moving to or from it, and from any shard in which it votes.

`kiseki_shards_on_slow_disks{reason}` says how many shards that a node leads have not got there, and what holds them back:

| `reason` | Meaning | What to do |
|---|---|---|
| `waits` | Its voters changed a short time ago, or this leader is new. | |
| `turn` | Another shard is being changed. | |
| `maintenance` | The cluster or the shard is in maintenance, or the switch is off. | |
| `another_change` | A split, a merge, or another change of its members. | |
| `node_drains` | A node drains. | Wait for the drain. |
| `lost_disk` | A member has lost its disk. | Replace the disk, or evict the node. |
| `node` | One of its voters does not answer, has an older version, does not know its disk, has run for less than 2 hours, or is switched off. | Repair or upgrade it, or set `KISEKI_SYSTEM_DISK_KIND`. |
| `no_fast_nodes` | Too few nodes are fast. | |
| `fast_nodes_full` | Each fast node would have more than twice the average number of votes. | Add a fast node. |
| `behind` | The node that is to get the vote has not got everything yet, too few nodes would have the shard's base, or a voter that stays is not ready to go on without the one that leaves. It is tried again after a minute. | If it stays so: see what its nodes log. |
| `failed` | The last try did not succeed. It is tried again; the log says why. | |

### Shard maintenance mode

```bash
kiseki-admin maintenance on --shard <shard-id> --control node1:9100,node2:9100,node3:9100 --ca ca.pem --cert admin.pem --key admin.key
kiseki-admin maintenance off --shard <shard-id> --control …
```

The shard takes no new writes until you turn it off; the others go on. It is refused while the shard is being split or merged. See
[Maintenance mode](#maintenance-mode) for what goes on meanwhile.
`kiseki-storage shards maintenance <shard-id> on|off` does the same, and has to be sent to the node that leads the control plane.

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

A device is one of a node's data devices: a path of `KISEKI_RAW_DEVICES`, or the file `data.dev` if
that is not set. A node speaks of its own devices only, so ask the node that has the device.

```bash
kiseki-admin --endpoint http://node1:9090 device list
kiseki-admin --endpoint http://node1:9090 device show <device-id>
kiseki-admin --endpoint http://node1:9090 device evacuate <device-id> [--throughput <mb/s>]
kiseki-admin --endpoint http://node1:9090 device cancel <device-id>
kiseki-admin --endpoint http://node1:9090 device remove <device-id>
```

To take a disk out of a running node:

1. `device evacuate`. The device takes nothing new, and what is on it is copied to the node's other
   devices of the same kind. It is refused if they have not enough room, if another device of the node is
   being evacuated, or if the audit log would then take more than a tenth of what is left. Add a
   device in those cases, or drain the node.
2. `device show` says how far it is, and why it waits if it does. An evacuation goes on after a
   restart of the node. A rate that was given with `--throughput` does not: then
   `rebalance_rate_mb_s` holds, and if that is 0 nothing is moved.
3. When its state is `removed`, `device remove` answers with the path and the serial number of the
   disk, what else is on the same disk, and whether it can be pulled. Until then it is refused (I-D5).
4. Take the path out of `KISEKI_RAW_DEVICES` before the node starts again.

What cannot be read from the device is stored again from other nodes. `device show` counts what waits for
that (`waits_for_repair`), what no node that answers has (`lost`), what nothing uses but a retention
hold keeps (`held`), and what no object uses but an upload may still ask for (`not_asked_for`). The last goes after a day in
which nothing asked for it and the node did not restart. As long as one of them is above 0 the device is not given up.

A dead disk is shown as `failed`. It can be evacuated too, and then everything on it comes from other
nodes. That a device is missing, and that it is there again, is in the audit log.

To add a disk, add its path to `KISEKI_RAW_DEVICES` and restart the node. Use a path below
`/dev/disk/by-id`, because a name like `/dev/nvme1n1` can be another disk after the next start. The node
does not format a disk that is mounted, is one path of a multipath device, or carries a filesystem, a partition table or a
volume, and does not start with it;
clear it with `wipefs -a` first if it is really free.

Automatic evacuation on SMART wear (I-D3) is **not built**: nothing reads SMART values.

A device's state is stored on its node: `Healthy`, `Evacuating` or `Removed` (ADR-050).
Node states (`Active`, `Degraded`, `Failed`, `Draining`, `Evicted`)
change only by a [drain](#drain-adr-035-5): no component sets `Degraded`
or `Failed`.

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

```bash
kiseki-admin maintenance on   --control node1:9100,node2:9100,node3:9100 --ca ca.pem --cert admin.pem --key admin.key
kiseki-admin maintenance show --control …
kiseki-admin maintenance off  --control …
```

While the cluster is in maintenance it takes no new data on any node (I-O6). It takes a cluster admin's certificate, is in the audit log
before it takes effect, and **lasts until you turn it off**, also across restarts. `kiseki_cluster_maintenance` is 1 meanwhile; set an alert on it.
`show` works for the on-call roles too. `off` says what is still in maintenance: the cluster and a single shard are set apart from each other.

`maintenance on` waits until every node goes by it and has stored what it took before. If that is not so after two and a half minutes, it says what is
left and ends with an error; the maintenance stays set, and `show` tells when it is in force. Data that an NFS client has written and not committed is stored
after one to two minutes. If a node does not answer, it takes no new writes either, because it cannot confirm the setting; but what it took before may not be stored.

**What clients see.** Reads go on. Writes are refused and may be tried again: 503 over S3, `DELAY` over NFS, `UNAVAILABLE` over the native API.
An NFS client waits until it is over. A FUSE mount tries for 30 seconds and then reports an I/O error. A bucket cannot be created. Changes of the
rights of a file are refused too, those of a bucket or tenant are not.

**What waits:** splits and merges, by themselves or yours; the freeing of deleted data, so the disks do not get emptier; compaction; sealing data
under a new key epoch, and with it the retirement of an old one. An unfinished upload does not run out of time.

**What goes on:** a split or merge that has begun; the repair of lost copies; draining, evicting or forcing out a node, and evacuating a device;
the audit log and its pipeline; keys.

It is not the quiet state that a copy of the disks needs: logs and snapshots are still written. Stop the nodes for that.

A cluster of one node has no maintenance mode: stop its clients.

**Upgrade all nodes before you use it for the first time.** A node of a version that does not know the setting stops its control plane when it hears of it.

---

## Schema migration on upgrade

Kiseki uses versioned on-disk formats; the superblock on each data
device carries a format version (ADR-029). This page has not verified
the migration path that consumes it.

Because maintenance mode leaves logs and snapshots going (above), a schema-changing
upgrade must be done with **all nodes stopped**:

1. **Read the release notes** for migration requirements. Not every
   release requires migration.
2. **Stop client traffic**, with `kiseki-admin maintenance on` or at the
   source.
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

For releases that change neither the on-disk format nor what the nodes say to each other. **Not** to or from a release that has
`kiseki-admin operation-records pipeline`, or `operation-records limits` and `hold`, on one side only: an older node cannot follow the audit
log beyond such a command. Stop all nodes for it, as above. Once a tenant has turned a pipeline on, do not go back to a release
without it: it would remove records that the tenant's receiver never had.

The same holds for leases on files (`AcquireLease` of the native API). Upgrade all nodes before the first client takes one, and do not go back
afterwards: an older node cannot follow the log of a shard that has one.

And for the retirement of system keys (`kiseki-admin keys retire`): upgrade all nodes and keyservers before the first one. An older keyserver erases no key, so a shred and
`keys destroy` count as erased only once all keyservers are upgraded. Each of them has to start with an empty data directory once, one after the
other, and never the next one before the last has its vote again ([how](key-management.md#when-a-keyserver-does-not-start-because-of-its-slots)).

And for compression (`kiseki-admin compression on`): upgrade all nodes before the first tenant turns it on, and do not go back afterwards. An older
node cannot follow the control plane beyond it, and cannot read what is stored compressed.

And for quotas (`kiseki-admin quota set`): upgrade all nodes and all mounts before the first one is set, and do not go back afterwards. An older
mount takes a limit on operations for a server that is away: after 30 s it gives up, and what it has not sent is lost.

And for `kiseki-admin shards by-itself`, `shards limits`, `shards merges`, `shards keep` and `shards bounds`: upgrade all nodes before the first use. Until all are upgraded no shard is split or merged by itself, and no vote moves in a shard in which an older node votes.

1. Do not drain the node: a drain is for good. Clients are not steered
   away first, so expect their requests to that node to fail over while
   it is down.
2. Stop the node.
3. Upgrade the binary.
4. Start the node.
5. Wait until `kiseki-admin shards` shows a leader for every shard and
   the node's log shows it serving.
6. Repeat for the next node.

Only one node may be down at a time on a 3-node cluster, or quorum is
lost.
