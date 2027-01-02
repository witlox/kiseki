# Shards

A shard is a part of the names of one bucket, with a log of its own. All writes to it go through the node that leads it. Three nodes vote on what is written;
every other node has a copy of the log too. More shards mean that more nodes share the work of a bucket.

Normally you have nothing to do: a cluster splits large and busy shards, merges quiet ones, and keeps the votes on fast disks by itself. This page says how to see that, what holds it back, and how to do it by hand.

The connection of `kiseki-admin` comes from the environment, as in [Nodes](nodes.md).

## See them

```bash
kiseki-admin shards                                                   # all, each with its leader
kiseki-admin shard list --control node1.example.com:9100              # those that node1 has, and how far they are
kiseki-admin shard list --tenant <tenant-id> --control node1.example.com:9100
kiseki-admin shard show <shard-id> --control node1.example.com:9100
```

## What a bucket with several shards cannot do

A rename between two shards fails (`EXDEV`). `mv` copies and deletes then, other programs may give up. So the cluster does not split a bucket by itself that is used as a file system, and you should not mount one that
was made with several shards.

## A bucket that begins with several shards

A bucket made over S3 has one shard, and gets more when it is large or busy. If you know that a load comes, make it with several. A cluster administrator allows it, and the tenant's administrator asks:

```bash
kiseki-admin shards bounds <tenant-id> min=1 max=12      # the cluster's administrator
kiseki-admin bucket make trials shards=6 keep            # the tenant's administrator
kiseki-admin rights set trials rights.txt                # nobody can use it before that
```

- Without `keep` the cluster merges the shards again if they stay quiet.
- Buckets cannot be deleted, and each shard is a group on every node. It is refused if the tenant would have more than 128 shards, or the cluster more than 192.
- Every node has to answer and to have room, or nothing is made; the answer names the nodes that are in the way. Three nodes have to take shards, so with three of which one drains nothing is made.
- If a node dies in the seconds after it was chosen to lead a shard, that shard takes no writes until the node is back. The command says which shards have no leader after 30 seconds.

A cluster administrator can make a bucket for a tenant with [`kiseki-admin topology namespace-create --shards`](../reference/cli.md#topology), with 64 at most.

## Split or merge by hand

```bash
kiseki-admin shard split <shard-id>
kiseki-admin shard merge <shard-id> <shard-id>
```

Clients go on meanwhile. For a moment the writes to one half of the names wait, and a client may get a 503 and has to try again.

- `ABORTED`: it was given up, and nothing has changed. `DEADLINE_EXCEEDED`, after 18 seconds: it goes on; look with `shard list`.
- **Split** cuts in the middle of the names. Not split are the first shard of the cluster, a shard of no bucket, one in maintenance, and on a cluster of one node a shard that has data.
- **Merge** takes two shards that are next to each other, in either order. It is refused if the bucket would then have fewer than three shards for every two nodes, or while one of them is being split or merged.
- After a merge the emptied shard stays until no node needs its log: then its files are deleted on every node. A node that is away may need it, so nothing is closed until that is back or evicted.
  `kiseki_merged_shards_open` says how many wait.

## Turn off what the cluster does by itself

```bash
kiseki-admin shards by-itself off        # and on
kiseki-admin shards limits               # when it splits
kiseki-admin shards merges               # when it merges
kiseki-admin shards keep <bucket> on     # the tenant's administrator: do not merge the shards of this bucket
```

`by-itself off` stops splits, merges and moves of votes. `KISEKI_SHARDS_BY_ITSELF=off` does it for one node. [Options](../reference/cli.md#shards--forwarding). Each step is in the audit log with its reason.

## Splits that begin by themselves

The node that leads the control plane looks at all shards once a minute. It splits a shard that

- has a million objects, or 10 GiB in objects of at most 64 KiB, or takes 8 MiB a second into its log over 10 minutes; or
- belongs to a bucket with at least 100,000 objects that has fewer than three shards for every two nodes.

If it does not, `kiseki_shards_not_split{reason}` and its log say why:

| `reason` | Meaning | What to do |
|---|---|---|
| `file_system` | The bucket had a directory, a rename, or a file written again in place | Nothing: it goes on working, and the shard grows. Or split it by hand, if renames that fail are acceptable |
| `node` | A node's disk is above its soft limit, a node did not answer, or it has another version. The log names it | Repair, upgrade or evict that node |
| `voter_drains` | One of its voters drains | Wait |
| `votes_move` | It has a voter too many at the moment | Wait |
| `maintenance` | It is in maintenance | |
| `waits` | A split of it was given up. It is tried again after 2 hours, then twice as long each time, up to 24 | Remove the reason that the log names, or split it by hand |
| `too_large` | More than four million objects: reads of the bucket would stop for half a minute | Split it by hand when it suits |
| `shards_of_namespace`, `shards_of_tenant`, `shards_of_cluster` | The bucket has 64 shards; or, for a split because of the number of nodes, the tenant has 128 or the cluster 256 | |
| `no_leader` | It has no leader | [Troubleshooting](troubleshooting.md#a-shard-has-no-leader) |

- After a split both halves are left alone for a while. One name that is written all the time makes one half as busy as the whole was: spread such writes over more names.
- No split begins while a node that answers cannot open the new shard, for example because its disk is full.
- `kiseki_shard_splits_stuck` above 0: a split or merge is neither made nor given up after 10 minutes. Look for a shard without a majority.
- A cluster of one node splits nothing by itself.

## Merges that begin by themselves

Two shards next to each other are merged if for 24 hours without a break

- both together had fewer than a quarter of the objects, bytes and writes for which a shard is split; and
- the bucket keeps three shards for every two nodes without one of them.

One merge is made at a time in the whole cluster. After a split nothing of that bucket is merged for a week. `kiseki_shards_not_merged{reason}` says how many pairs are held back. If that lasts for a week, the log of the node that leads the control plane names the pair and the reason once a day.

| `reason` | Meaning | What to do |
|---|---|---|
| `another` | A split or merge is on its way | Nothing |
| `not_closed` | A merged shard is still open because a node that is away may need its log | Bring the node back, or evict it |
| `too_large` | The lower one has more than 100,000 objects or chunks: reads of the bucket would stop for about half a second or more | Merge it by hand when it suits |
| `file_system` | The bucket is used as a file system. Its renames would work, and fail again after the next split | Merge it by hand if that is acceptable |
| `voter_drains` | A voter of one of the two drains | Wait |
| `no_leader` | One of the two has no leader, or does not say how far its log has come | |
| `leader` | The leader has not seen them quiet for as long, for example because it was restarted | Nothing |
| `turn` | They were not asked about yet: 16 pairs a minute are | Nothing |
| `refused` | The control plane refused it less than an hour ago; its log says why | Nothing |
| `audit` | The audit log does not take the request, and nothing begins without a record | See to the audit log |
| `node` | A node's disk is above its soft limit, a node has not read the logs to their ends, has another version, or did not answer | Repair, upgrade or evict it |
| `deltas` | Small objects are kept out of the log at the moment, so its bytes say little | Usually a disk is nearly full: [metadata](../install/planning.md#how-much-space-for-metadata) |

## Votes that leave slow disks

A write is confirmed when a majority of the shard's voters has it on disk. If the nodes have different disks, the cluster gives each shard a majority of voters, and a leader, whose logs are on fast ones. No data moves, as every node has every shard. A shard has one voter more for a moment, and never one less.

A node asks the kernel whether the disk behind `KISEKI_DATA_DIR` rotates. Virtual disks often say that they do: set [`KISEKI_SYSTEM_DISK_KIND`](../reference/settings.md#disks) there. How much faster a cluster gets by this has not been measured.

After a change a shard is left alone for 2 hours, then 4, up to 24. A node takes part once it has run for 2 hours. `kiseki_shards_on_slow_disks{reason}` says how many shards have not got there:

| `reason` | Meaning | What to do |
|---|---|---|
| `waits` | Its voters changed a short time ago, or this leader is new | |
| `turn` | Another shard is being changed | |
| `maintenance` | The cluster or the shard is in maintenance, or the switch is off | |
| `another_change` | A split, a merge, or another change of its members | |
| `node_drains` | A node drains | Wait |
| `lost_disk` | A member has lost its disk | Replace the disk, or evict the node |
| `node` | A voter does not answer, has another version, does not know its disk, has run for less than 2 hours, or is switched off | Repair or upgrade it, or set `KISEKI_SYSTEM_DISK_KIND` |
| `no_fast_nodes` | Too few nodes are fast | |
| `fast_nodes_full` | Each fast node would have more than twice the average number of votes | |
| `behind` | The node that is to get the vote has not got everything yet, or a voter that stays is not ready | If it stays so, look at the logs of its nodes |
| `failed` | The last try did not succeed; the log says why | It is tried again |

More: [ADR-033](../decisions/adr/033-initial-shard-topology.md), [ADR-034](../decisions/adr/034-shard-merge.md).
