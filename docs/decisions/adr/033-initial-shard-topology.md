# ADR-033: Initial Shard Topology, Ratio-Floor Splits, and Persistent Namespace Shard Map

**Status**: Accepted
**Date**: 2026-04-25
**Deciders**: Architect + domain expert
**Adversarial review**: 2026-04-25 (10 findings across ADR-033/034/035: 3H 6M 1L, all resolved)
**Context**: ADR-026 (Raft topology), ADR-030 (small-file placement), I-L10, I-L11, I-L12, I-L15, A-N1..A-N5

## Problem

Kiseki's namespace-to-shard mapping is hardcoded: one shard per namespace,
stored in-process memory only (`NamespaceStore` is `RwLock<HashMap>`), and
the gateway routes all writes to `ShardId::from_u128(1)`. This creates:

1. **Single-leader bottleneck**: all writes for a namespace serialize
   through one Raft leader on one node.
2. **No data distribution**: multi-node clusters cannot use all nodes
   for a namespace's write traffic.
3. **No persistence**: shard map is lost on process restart; no source
   of truth for routing.
4. **Dead code**: `auto_split::execute_split` exists but is never
   called, and the split plan assigns the new shard's leader to the
   old leader (`info.leader.unwrap_or(NodeId(1))`).

### Scale target

At cluster sizes of 3–100 nodes, a namespace should use multiple shards
from creation so writes distribute across nodes from day one, not only
after reactive splits fire.

## Decision

### 1. Initial shard topology (I-L10)

When a namespace is created, compute:

```
initial_shards = max(min(multiplier × node_count, shard_cap), shard_floor)
```

| Parameter | Default | Configurable by |
|-----------|---------|-----------------|
| `multiplier` | 3 | Cluster admin (cluster-wide); tenant admin (per-namespace, within admin envelope): a number of shards and not a multiplier, §1a |
| `shard_cap` | 64 | Cluster admin only |
| `shard_floor` | 3 | Cluster admin only |
| Per-tenant min/max envelope | none | Cluster admin sets per-tenant bounds; tenant admin overrides within them |

The control plane creates `initial_shards` Raft groups with disjoint
`hashed_key` ranges covering the full 256-bit key space. Ranges are
computed by uniform subdivision:

```
range_size = (2^256 - 1) / initial_shards   (integer division)
shard[i].range = [i * range_size, (i+1) * range_size)
shard[last].range_end = [0xFF; 32]           (absorb remainder)
```

#### Atomic namespace creation (ADV-033-1)

Creating N Raft groups is N distributed operations that can partially
fail. Namespace creation uses a two-phase protocol:

```
Phase 1: Create Raft groups
  1. Mark namespace as state=Creating in the control plane Raft group
  2. Create all N Raft groups in parallel, wait for each to reach quorum
  3. If any group fails to form within timeout (default 30s):
     - Tear down all successfully created groups
     - Remove the Creating namespace entry
     - Return error: "namespace creation failed: shard N did not reach quorum"
  4. Concurrent CreateNamespace for the same namespace is rejected
     while state=Creating

Phase 2: Commit shard map
  5. Write all N ShardRange entries to the namespace shard map atomically
  6. Transition namespace state: Creating → Active
  7. Namespace is now routable
```

The `Creating` state prevents partial-key-range coverage. No writes
are routed to the namespace until all shards are healthy and the map
is committed.

### 1a. A bucket that a tenant's admin makes (I-L10; architect default, 2026-12-31, rev 3)

*ist before this:* the bounds for a tenant exist in a store in memory that no server uses. A cluster admin's route for new namespaces takes any number of shards. A bucket that a client makes over S3 has one, and a tenant's admin has no say in it.

(Rev 1 had one number for all buckets that a tenant's clients make next. Its review found that renames would have failed in each of them from the first day (`I-L8`), that all shards of a bucket would have had the same three voters, that caps which only the making node checks can be passed, and that a number that is set, used and set back catches other buckets too. A client's request is no place for this choice.)

**Three ways to a namespace.**

| Who | How | Shards |
|---|---|---|
| a client | S3 `CreateBucket`, first touch | 1, as before. It gets more by itself when it has objects enough (§3b) |
| the tenant's admin | `kiseki-admin bucket make <name> shards=N [keep]`, with the certificate of a tenant's admin | the verified `resolve_tenant_requested_shards` of N and the tenant's bounds: more than `max` is refused, fewer than `min` becomes `min` |
| a cluster admin | the route of §1 | N, *at most 64*, or the formula of §1. The bounds are not for them |

**The bounds of a tenant**, `min` and `max`, are a setting of the control plane, by a cluster admin: `kiseki-admin shards bounds <tenant> show | min=N max=N | off`, with 1 ≤ `min` ≤ `max` ≤ 64 (§1's cap). The tenant's admin can read them. Without bounds the request is refused, and says who can set them: a shard is a Raft group on every node, so many of them are given and not taken (G67).

**`bucket make`** is asked of the node that leads the control plane. It first catches up with the control plane's log, and it makes one at a time: the next is looked at when the shards of the last have leaders, or after 30 seconds, because before that the disks do not show what they take. Others wait meanwhile, and `kiseki-admin` gives up after 90 seconds; what waited until then is not made. *If the control plane does not answer within 20 seconds, the next is looked at although the last may still be made:* the caps can then be passed by one bucket.
0. *The name* must be one that S3 `CreateBucket` takes, and its id is worked out as there. Another could not be reached over S3, and buckets cannot be deleted.
1. *The caps of §3b:* it is refused if the tenant would have more than 128 shards afterwards, or the cluster more than 192. They are counted as there, with those that a merge has left open and those of reserved splits. *The last quarter of the 256 is kept for splits:* two tenants could otherwise take all of it, and nobody would get shards for the nodes any more. The refusal tells a tenant's admin that the cluster is nearly full. *How full* can be found out by trying smaller numbers, which is accepted.
   *Everybody's shards count,* also those of buckets with one: with 192 of them in the cluster, or 128 in the tenant, `bucket make` is always refused. The making node's log has both numbers, for a cluster admin.
   *Caps, bounds, maintenance and the chosen nodes are looked at again* after steps 2 and 3, just before the command is proposed: a node that is drained and evicted meanwhile would never begin the shards that it is to lead, and nobody else would. This node proposes the command itself: it never goes through another node, which would not have looked. A bucket that a client makes meanwhile can add its one shard; the last quarter has room for that. A cluster admin's route is held to no cap, and can go beyond it at any time.
2. *Every node that is not evicted is asked whether it has room* for as many shards, by the question that a split asks (`RoomForAShard`, with the number in a new field). *Each node opens all of them when it applies the command, and one that cannot open a shard stops.* A node that is too full is named, and nothing is made. The same holds for one that does not answer, unless it is no voter of the control plane and was already silent an hour ago, when this node last asked. Such a node is left out of the placement and opens the shards when it is back (as in §3b: in a large cluster some node is always away).
   *Measured (2026-12-31, release build, one NVMe disk):* 64 empty shards take 14 MiB of disk, 27 MB of memory, 680 threads and 270 open files. Opened one after another they take 28 s, and the control plane applies nothing meanwhile. With 16 at a time it is 8.5 s, and 4.5 s with all at once. 32 at a time are opened. So the highest `max` stays 64. The node must have room for 4 MiB for each shard after the first below the soft limit of its system disk.
3. *The request is on record* (`I-A7`), in the tenant's trail, with the number of shards that it gets.
4. The namespace is made with the same command as a client's, in one entry of the control plane's log with its name and its list. *Its list* is the one that the tenant's settings give to a namespace that an operator makes (ADR-059 D8): the tenant's admin sets rights with `rights set`, and does not become an owner of data.
5. *The leaders are taken in turn* from the nodes that take shards and have answered, and the voters with them, as in the cluster admin's route. The turn begins at another node for each bucket, by its id. *Each shard gets three voters,* or as many as there are nodes that are not evicted. If fewer take shards now, because others drain or are away, nothing is made: the shards would stay with one or two voters, and stop with the first node that does.
6. *With `keep`,* its shards are kept (`shards keep <bucket> on`, ADR-034 §4a), by a second request that the command line sends. It is a choice, because buckets cannot be deleted and the cluster's setting does not reach a kept one: three empty buckets of 64 shards would close step 1 to everybody until their owner lets go, or a cluster admin merges them pair by pair. *Without it* the cluster merges the shards again if they stay quiet. The answer says after how many hours that can begin, and if `keep` was asked for and failed.
7. It answers when each shard has a leader, with their number. After 30 seconds without one it says which shards take no writes yet.

**A limit.** Only the node that is to lead a shard first begins its group. If it dies between 2 and 5, its shards take no writes until it is back; if it never comes back, that part of the bucket's keys never does, and the name is lost. It is a bucket that was made seconds ago and has nothing in it. The same can happen to a client's bucket today, with one node instead of several. That another voter begins such a group is an item of its own.

A name that is taken is refused, whoever has it, as over S3. If it is the tenant's own bucket, the refusal says how many shards it has and whether they are kept: whoever repeats a request whose answer was lost learns what became of it.

**The command reads the bounds first.** If `min` would make more shards of N, it stops and says the number to ask for. When the bucket is made it says, as the documents do before, that in a bucket with several shards a rename between two of them fails (`EXDEV`, `I-L8`), so it is not one to mount as a file system. `mv` copies then, and programs that write a file aside and rename it fail.

**Versions.** The bounds are a new command of the control plane and a new field of its snapshot, which is left out while no tenant has any. All nodes are upgraded before the first bounds are set. The limit of 64 in the cluster admin's route is not checked when a command is applied: an older log can have more.

**Without a control plane** (one node) there are no bounds, and the request is refused.

**Not built:** the multiplier of §1 as a setting, of the cluster or of a tenant.

### 2. Leader placement policy (I-L12)

At shard creation, split, and merge, the initial leader is placed on
the node currently hosting the fewest leaders *for that namespace*, with
deterministic tie-break on lowest `NodeId`.

**No post-hoc balance invariant.** Drift between placement events is
permitted. Operators may trigger explicit rebalance via a future
`RebalanceNamespace` RPC (out of scope for this ADR).

**Placement eligibility (ADV-033-8)**: the I-L12 placement engine
considers only nodes in `{Active, Degraded}` state. `Degraded` nodes
are eligible because they are still serving traffic. `Failed`,
`Draining`, and `Evicted` nodes are excluded. `Degraded` nodes are
also eligible as drain replacement targets (ADV-035-10).

**Amended 2026-12-29 (spec precedence).** `I-N1` gives a `Degraded` node no new shard, so it is given none to lead either; the
verified `node_accepts_new_leadership` says the same. It stays eligible as a replacement voter. Nothing records a node as `Degraded` yet.

**Built 2026-12-29** for a split and a drain (`kiseki-server/src/leaders.rs`). The leader of the shard that is split starts the new shard's
group, as §3a has it, because it is known to be up. Once the map has the new shard, it hands it to the voter that leads the fewest shards of the
namespace. One attempt: what does not work out stays as it is. A new namespace gets its leaders in turn from the list
of nodes (`I-L10`), and a bucket that is made by its first use has one shard, on the leader of the control plane. A merge makes no shard, and the upper
one keeps its leader.

### 3. Ratio-floor auto-split trigger (I-L11)

A background evaluator in `kiseki-control` monitors the shards-per-node
ratio for every namespace on every topology change event:

- Node added (Active count increases)
- Node drained/evicted (Active count decreases — may reduce shards,
  but ratio improves because denominator shrinks)
- Namespace created (new namespace with fresh shards)

**Trigger condition:** for any namespace where
`shard_count / active_node_count < ratio_floor` (default 1.5),
auto-split fires for the largest shard(s) in that namespace until
`shard_count >= ceil(ratio_floor × active_node_count)`.

The ratio-floor trigger reuses the same split mechanism as the I-L6
per-shard ceiling trigger. Both produce a `SplitPlan` that:
1. Computes the midpoint of the shard's key range
2. Creates a new Raft group for the upper half
3. Redistributes deltas by key range
4. Updates the namespace shard map atomically

**Ordering with I-L6**: either trigger independently suffices. If both
fire simultaneously for the same shard, only one split executes (the
shard is locked during split); the other re-evaluates after completion.

**Rate limiting (ADV-033-7)**: ratio-floor splits are bounded to
`max(1, active_node_count / 5)` concurrent splits cluster-wide.
Remaining splits are queued. This prevents bulk node-add events
(e.g., scaling from 3 to 50 nodes) from overwhelming the control
plane Raft group with shard map updates. The `shard_cap` takes
precedence over the ratio formula: if `ceil(ratio_floor × node_count)
> shard_cap`, the namespace stops at `shard_cap` shards and the
sub-floor ratio is accepted as a known limitation until the cap is
raised.

Step 3 is replaced by §3a. *ist (2026-12-25):* nothing triggers a split by itself; `SplitShard` is the only way to one. Without a
control plane (one node) it still replays the upper half's history, and refuses a shard that has data.

#### 3b. When a split begins by itself (I-L6, I-L11, I-SF4, I-O6; owner and architect, 2026-12-31, rev 3; built 2026-12-31)

The owner's decisions (2026-12-30): splits begin by themselves, on by default, with a switch for the whole cluster; in maintenance nothing
begins by itself; how busy a shard is, is an average over a window. The rest are architect defaults. How a split is made does not change (§3a), but for one thing: when it begins (below, "A shard that cannot be opened").

**Who decides.** The node that leads the control plane, once a minute, from its own replicas: every node has every shard (ADR-026, stage 1).
It proposes the same `PrepareSplit` as an admin's `SplitShard`, with the voters of the shard as members and its leader as the first leader. So there is no new entry in the control
plane's log that an older node could not read, and every check of `PrepareSplit` holds. It begins nothing in its first 10 minutes as leader.

**What is measured, for each shard.**

| Dimension of `I-L6` | What it is | Default ceiling |
|---|---|---|
| delta count | the rows that the namespace has (objects, directories, versions that are kept), times the shard's part of the keys | 1,000,000 |
| byte size | the same for the bytes of objects that are no larger than the largest inline size (64 KiB, `I-SF1`) | 10 GiB |
| write throughput | the bytes that the shard's log takes a second, payloads of small objects included, averaged over 10 minutes | 8 MiB/s |

- The log's own count is of no use: it counts every entry that ever was, so a shard with one object that is written over ten million times would be split again and
  again. And the entries that are kept are few, since the log is pruned every few seconds. What a large shard costs is the base that a node pulls which has nothing
  (ADR-040 §D6.2): its rows and its small objects. Large objects are not in it: they are chunks, and no split moves them.
- *The part of the keys, and no count by shard.* A key is a keyed hash of a name, so a shard's rows are its part of the namespace's, but for chance. The sums by namespace are in the batch that changes the
  rows already (ADR-025, Q3). They do not wait for the rows to move at a cut, so nobody splits a shard again because its old rows are still there. And one name with a great many versions
  makes the namespace look larger, not one half of each split.
- An object of up to 64 KiB can be a chunk as well (ADR-030 §3). It is counted all the same, since its row does not say. So a shard can be split earlier than needed, never later.
- *Throughput.* The bytes that the replica has taken in, over the time that went by: on this node's clock, or by the log's own word if that is more. While clients write, the log's leader says every few seconds up to when it has decided (ADR-047 R3-4),
  so a replica that catches up does not look busy. (With nothing but entries that carry no time it does, and a shard is split too early.) Above 10 MB/s small objects are kept out of the log for a while (`I-SF7`), and the log looks quiet then. That while counts as time at the ceiling, but only if the
  rate was at the ceiling when the threshold went to its floor: it also goes there for a full disk, and an idle shard must not be split for that.
- The three are compared by the verified `should_split_3d`. A limit of 0 is refused, and so is one that is below a hundredth of its default, and one of more than two million rows (below).

*Why a million rows (measured 2026-12-31, release build, one NVMe, nothing else running).* At a cut each node's store hands over the rows in one batch: 0.04 s with 10,000 rows, 0.39 s with 100,000 and 5.6 s with a million. Reads of
the namespace wait that long, and answer "try again" after a second. Ten million would be a minute. Whoever sets the limit higher is told so by the command. *A shard that seems to have more than
four million is not split by itself:* it can come to that while splits are held back, and nobody asked for a pause of half a minute. A warning says so, and an admin splits it when it suits. No limit can be set above two million, so that
there is time between the limit and that size.

**What begins a split,** in this order:
1. *A ceiling* (`I-L6`). A shard at or over one of the three.
2. *Too few shards for the nodes* (`I-L11`), by the verified `ratio_floor_satisfied_milli`. Nodes are the members of the control plane that are neither evicted nor draining. The merge
   counts the draining ones as well (ADR-034 §2a), so that no merge makes what a split undoes. The shard with the widest range goes first, then the lowest id.
   *Only a namespace with 100,000 rows or more takes part* (G64, amends `I-L11`): a bucket that is made by its first use has one shard (§2), and with the rule as it was a hundred
   nodes would open 64 Raft groups on every node for each empty bucket. These splits stop when the cluster has 256 shards, or the tenant 128, those included that a merge has left open, with a warning. No tenant counts for more than 128 of the 256: splits at a ceiling have no such limit, and one tenant's must not end those of all others. Neither number was
   measured: each shard has two databases of its own on every node.

**Never by itself: a namespace that is used as a file system** (G64; `I-L8`). A rename from one shard to another is refused with `EXDEV`. As long as a bucket has one shard every rename of a file works, and programs that write a
file under another name and then rename it need that. So a namespace is left alone once it had a directory, a file that was written again in place, or a rename. Each node notes that
when it applies such an entry, and when it takes a base with a row that shows it: of a directory or a link, of a file that NFS or a mount made, or of a renamed object. So
the decider asks every node before it proposes, and one that has the note is enough. At a ceiling there is a warning and a metric instead, and an admin can still split it. This ends when a rename across shards is built.
What was there before a node had this version is found when its store is first opened: directories by an older mark, files of NFS and mounts by their rows.
*Not caught:* a namespace whose nodes have all been rebuilt from a base since its last directory went and that has no row any more which shows it (a base does not carry the note); a bucket that only S3 has used, was split, and is mounted afterwards; a first file or rename between the nodes' answers and the cut; and, from before this version, files that S3 made and somebody wrote again in place or renamed, until the next such change.

**What holds it back.**
- The switch, for the whole cluster, and `KISEKI_SHARDS_BY_ITSELF=off`, with which a node begins none when it leads. An admin's `SplitShard` works as before.
- Maintenance of the shard, as its log says (`I-O6`). A split that has begun goes on. Maintenance of the cluster holds back all of them (ADR-025, 2026-12-31).
- *A node that does not agree.* Every node opens the new shard, so the decider asks each one that is not evicted right before it proposes (`RoomForAShard`, between nodes only): whether its system disk is below its soft limit (`I-SF2`), whether
  the disk that has its intents is too, and whether it knows the namespace as a file system. One that is above a limit, or of an older version that does not know the question, holds the split back. So nothing begins during an upgrade. One that does not answer
  holds it back too, but for an hour at most if it is no voter of the shard: in a large cluster some node is always away. It is named in a warning, and a metric counts it.
  Within that hour a bucket with one shard that grows by more than a thousand rows a second passes four million, and is an admin's to split.
- A voter of the shard that drains.
- A split or merge of the shard, or 64 shards in the namespace (§8). At that cap also a shard over a ceiling stays as it is; a metric and a warning say so.
- `max(1, nodes / 5)` splits and merges that are reserved in the whole cluster, an admin's included. One that has been reserved for 10 minutes is not counted any more, or a shard without a majority would hold up all; it is a warning.
- *A wait* (`I-SF4`), by the verified `next_placement_backoff_secs`: 2 hours, doubled each time, up to 24. After any split both halves wait before they are split for *throughput*,
  because one name that is written all the time makes one of the halves as busy as before. For rows and bytes there is no wait: the part of the keys halves with each split, so that ends by itself, and a bucket that grows by a thousand objects a second
  would have shards of four million rows when the first wait is over. After a split that was given up the shard waits whatever the next one is for: each try uses an id for good. The doubling ends when a shard has been left alone for twice its last wait.
  Every node watches the reservations and the map, and keeps the waits of what it sees. The one that asks notes it itself, also if it does not learn whether the split was reserved, since a split can be given up between two looks. It looks once more before each split. A request that the control plane refuses leaves no wait: nothing was reserved, and its id can be used. *Limit:* that is in memory, and another node can miss such a one, so a new leader can try once more than it should.

These limits are looked at by one node, before the request is put on record and again after that, for each split of the same minute: with the map and the switch of that moment. If they do not hold any more, the audit log says that the split was not asked for. The nodes are asked once a minute, about all namespaces.
The control plane does not check them. So a cap can be passed by one, or the switch come too late, if an admin's command is decided in the moment between that last look and the proposal, or if two nodes both take themselves for the leader. A round ends when the audit log takes no record, when this node does not lead any more, and when it is not known whether a split was reserved.

**A shard that cannot be opened.** Until now the server ends if it cannot open a new shard, and with a full disk each start would end the same way. That was a person's risk to take, and is none for a server that acts by itself. So the failure has to come before anything is decided:
- *A split begins only when every node has opened the new shard,* and not when a majority of its voters has. The driver of the shard's leader asks them (`HasShard`, between nodes only), twice a second, until each has said yes. A node that has said nothing at all for 10 s is away, or of an older version, and is not
  waited for. One that has said "not yet" must say yes: an answer that is lost afterwards changes nothing. Once the split has begun nobody is asked any more, since keys stand still from then on. If one still has not after the 30 s of §3a, the split is given up, and nothing has changed. This goes for an admin's split too. So one node that can open no shard holds up all splits until it is repaired or evicted; the warning names it.
- *For a shard that is only reserved* the opener tries again, once a second, until it is open or the split is given up. It goes on with its other work meanwhile, and a shard whose parent is not open yet waits for that. Opening gives an error then instead of a panic.
- *Once the split is in the map* a node that cannot open the shard ends, as for a shard of a new namespace. After the two rules this is one that was away when the split began, or one that had opened the shard and cannot any more, as can happen to every shard it has. It must not go on instead: its control plane's log would stand still, and if it led, that of the cluster.
- *A leader without the new shard.* A node that comes back while the split is cut and not yet in the map can be elected to lead the shard that is split. It cannot take the split to the map then, and the keys that went take no writes. After 5 s it lets another voter lead.

**On record** (`I-A7`): the request, with what it was for, before `PrepareSplit`; the outcome by the driver, as for an admin's, or by the decider if the control plane refuses it. Without the first record nothing begins.

**Settings.** `kiseki-admin shards by-itself show|on|off`, and `shards limits objects=N bytes=N writes=N floor-from=N`, in the control plane; a cluster admin sets them, and the on-call roles of ADR-025 §H5 can read them (one new command; so all nodes are upgraded before
the first use, as for quotas). The fields for this in a shard's own configuration are not read in a cluster.

**Not covered.** The bootstrap shard, which is in no map. The namespace of the audit log's own segments (ADR-009): it would be split for its writes, and nobody has looked at what the removal of segments does with several shards. A cluster of one node, which cannot split a shard that has data.

*Reviews.* The code (a third adversary, 2026-12-31): one High, that a split which is given up between two looks of the decider left no wait, so that it was tried again each minute; six Medium, of which the text above has the caps, the one round of questions, older stores and the highest limit. The answers of rev 3, looked at by the same adversary: one High, that one lost answer to `HasShard` let a split begin on a node that had said "not yet". It is as above since. Rev 2 (another adversary, 2026-12-31): three High. A node that waits in the control plane's log for a shard that it cannot open never ends its start, and as leader stops the control plane of all; a wait after a split for rows lets the halves grow far beyond the size that was measured.
Rev 1 (adversary, 2026-12-31): five High. Renames that fail after a split; a server that ends for a shard that it cannot open; a shard that is split again before its rows have moved; a hot name whose halves are not smaller; the pause at ten million rows.

#### 3a. How a split keeps the state (I-L17; architect default, 2026-12-24; built 2026-12-25)

This replaces step 3 above, and answers D28f (ordering and rollback). D28f's note preferred the copy-then-cutover of ADR-034.
A cut is used instead because the new shard starts on the nodes of the old one: each of them has the state already, so
there is no copy that has to catch up.

**Words.** `S` is the shard that is split, `N` the new one, `m` the midpoint. Keys `>= m` are the upper half.

**Built (2026-12-25).** Steps 2 to 5 and 7 are in the shard's log, `kiseki-log`: the entries, the voters' note, the leader that cuts or
gives up, and the birth. The rows at `P` are in `kiseki-composition`. Steps 1 and 6 are in `kiseki-server`: the reservation
(`cluster_control/splits.rs`) and the driver, one task for each shard on every node, which acts while the node leads the shard
(`split_driver.rs`). A shard or a control plane without a majority thus holds up no other shard's split.

**The one deciding log is S's.** Begin, abort and cut are entries there, and the first of abort and cut wins. The control
plane carries the decision out. It never makes it, so an abort cannot overtake a cut that was proposed before.

1. **Prepare** (control plane). `PrepareSplit` makes every check that the map change will need (owner, midpoint, not
   retiring, no other split, the id is free) and reserves the id. While it is reserved, nothing may refuse the map change: merge,
   retirement, a second split of S and the deletion of the namespace are refused. The members of N are those of S, learners
   included. Each opens N's Raft group. A split has a number, the control-plane log index of its `PrepareSplit`. The
   reservation ends only with the map change or with S's committed abort. S's leader proposes an abort for a prepared split
   that has no cut and that nobody drives, also after a change of leader.
   *As built:* the members of N are the voters of S. Every other node opens N as a learner, as it does for every shard. The driver of S's
   leader makes N's first members, and gives the split up if N has no leader within 30 s of its first look at the reservation. A node in the members of a
   prepared shard is not evicted, and an evicted one cannot be a member. After an abort `AbandonSplit` ends the reservation, and each node closes N, also one that
   learns of it by a snapshot. *Limit:* the directory of its log stays on disk. The id of N is used once: the control plane keeps the ids
   that were given up, and takes none of them again, nor one of a Raft group of its own. So a command that comes late or twice is always about the same split.
   `m` is the midpoint of S's range in the *map* (2026-12-25), as this node has it after it has caught up with the control plane. S's log
   is made with the whole key space as its range. S's leader writes the range of the map into it, once, and begins no split before the two are equal
   (ADR-034 §2a, "A shard's log is told its range").
   *Opening is apart from the control plane's log (2026-12-25):* it takes a second or more, and while the log waited for it no node confirmed a read
   (`I-CS2`). Each node has one thread that opens and closes the shards of splits in the order of the log. Step 6 waits for it: the gateway's map of a
   node names N only once N is open there. A shard that cannot be opened still stops that node's control plane, once the split is in the map (§3b, 2026-12-31).
   *Begin waits for more since 2026-12-31 (§3b):* for every node that answers to have opened N.
2. **Begin** (S's log): `{number, N, m}`, once N has a leader and a majority of its voters have opened it. S is `Splitting`.
   S keeps the highest number it has seen in a begin or an abort, and refuses a begin that is not above it. An abort is valid
   without a begin. Until the cut neither voters nor learners of S change: the leader refuses it, and the cut or the abort
   follows within seconds, so the removal of a dead voter (ADR-047 R3-9) waits that long. A change that slips in all the same is
   harmless: the cut names the membership it was counted with. After the cut they may change, and N removes a dead voter by itself. A drain counts N as hosted
   from the preparation on.
3. **Stop the upper half.** Each voter notes durably `barred {number, m, index of the begin}` and acknowledges no intent with a
   key `>= m`. Nobody asks for the note: the voter takes it from the begin that its own replica has applied. The leader
   counts only answers that carry the note and the voter's intents together, from complete voters (ADR-047 R3-3), as many as
   R3-2 asks for. A seal does not stand in for the note, because it can be lifted before the cut. The leader puts every intent of the upper half in those answers into the log, also one that only one voter holds, and
   goes on when it has applied them all. A new leader begins this step again. The lower half goes on as before.
4. **Cut** (S's log): a delta, at sequence `P`. It carries the membership under which the notes were counted. Under another one it
   changes nothing and takes no sequence. S's range becomes `[start, m)`. S keeps a child record: `N, m, end, P`, and the settled
   floor, the exact set above it and `min_acks` as of `P`.
5. **Birth** (N's log): a delta at sequence `P + 1`. Whoever leads N proposes it, from the child record in its own replica of
   S. N's log begins with tip `P`, S's floor and set. So a late copy of an intent that S took does not enter N, a node without N's
   rows is behind `P` and not "caught up at 0", and a payload of N cannot have the key of one of S. A second birth changes
   nothing. Before the birth N's log takes no other command, `SetMinAcks` and `SettleFloor` included, and a voter of N accepts no
   intent before it has applied the birth, also after a restart. An unborn N answers a read barrier with `P` once its leader
   has confirmed that it leads: nothing can have been acknowledged in N yet.
6. **Map** (control plane): `RecordSplit` narrows S's entry and adds N's in one command. It changes nothing unless it is exactly the
   split that is reserved. It opens no shard: the preparation did. S's log decides a split, not the node that reports it: the control-plane leader
   takes a forwarded `RecordSplit` only if its own replica of S has the cut, and a forwarded `AbandonSplit` only if S's log has ruled the split out.
   Without the reservation it takes them only if the id of N is already used, because then no reservation can follow. A node that drains has left S,
   so it does not keep the control plane either (ADR-035, amendment 2026-12-25).
7. **End** (S's log), only after N's birth has been seen: S is `Healthy`, and the child record stays without the set of step 4, which
   the birth needs. No birth is proposed after it.

**What a voter refuses.** What its notes cover, and nothing by range: the range of a shard without data can be changed in other ways, and
a voter that lags behind would then refuse what the shard has. A voter also notes every cut in its applied state, so one
that joined after the cut has the note too. The cut does not lift a note: it
stays as a durable bound, because S's range never grows again, and because a voter that restarts has the old range until it has replayed
the cut. The note goes only when the voter's applied state, by entry or by snapshot, is at or past the index of the begin, has no
such split in progress, and has no child record for it: then the split was aborted. The node that takes the write checks the range once more when it
counts the copies, in the same applied state from which it takes the voters and the floor (ADR-047 R3-4).

**The range is checked when an entry is applied,** not only before it is proposed (*built 2026-12-24 for appends*).
- An append whose writer waits for the answer is refused with the range as the reason.
- An intent is refused by range only if a child record of S covers its key: then the notes were counted, and nobody was told
  that it is stored. Only the item is refused, not its batch, and its sequence counts as settled: otherwise the floor would wait for it
  for ever. Where the range was narrowed in another way, the intent enters (*built*).
- Entries about a namespace go by the namespace's own shard and not by a key. No range check applies to them (*built*).
- Entries that only change a reference count or the floor are not about a key either.

**What each node does at `P`.** Its hydrator gives the rows of the upper half to N, in the batch that sets S's position to `P`,
and sets N's to `P`. While a node hosts S or has rows of S, its hydrator of N does nothing before that of S has passed `P`. Any
other node starts from N's base. A node that has not the rows (it installed a base of S from beyond `P`) sees that N's log
begins behind a gap, and pulls N's base (ADR-040 §D6.2). A hydrator that cannot read the cut stops there and does not pass it.
- *The cut is applied alone,* as one batch with the rows, both positions, and a record of what was given to whom. A base has that
  record too.
- *A shard can come from a line of splits.* N's birth names all of them, each with its cut. N's hydrator waits for every
  one that this node hosts or has a position in, not only for its parent: the parent may be missing here and an older one still hold the rows.
- *Where N came first* by a base, its rows are newer than S's log up to `P`. In the batch of that base the node notes for
  every shard in the line that only a base may bring it to its cut. S's hydrator then pulls a base, and does not replay the log.
- *Limit:* a node that has rows of S and does not host it any more waits for ever. It loses nothing: it refuses reads, and after 30 s of
  waiting it says so in its log and in the stalled-shard gauge.
  Today every node hosts every shard. Whoever changes that has to remove the rows with the replica.
- *A row goes with its name:* by the token of its name if it has one, else by its `hashed_key`. The key of a renamed row becomes the
  token of its name, so that what is said about it later goes to the same shard (§6). That holds for a row that stays, too: it may
  have been made under a name of the upper half, and N knows nothing of it.
- *Small objects' bytes* (I-SF5): N's log does not have those of the rows that it was given. A node that may lack some for S notes
  the same for N before it applies the cut, and a node that installs a base of N notes it always. N's members are then asked for them.
  Until a member has N's rows it does not count as one that has everything, whatever its log of N says. *Limit:* a node that lacks bytes
  for S and does not host N stops S at the cut, and says so after 30 s. The preparation (step 1) opens N everywhere first.
- *An entry changes only rows of its own shard.* It has one of three outcomes: done, not done, or the row is another shard's. The
  third is no answer about the object, and it never replaces another outcome. The gateway then reads the row again and
  sends the change to its shard, within the same deadline. After that it answers 503, and the client may repeat. A
  delete waits for its outcome as a rename does. A delete by id is known by its place in the log, because two of them can be about
  one object.
- *References are released for what an entry removed,* and not for what its sender saw before: by then another delete can have been
  first, a flush can have replaced the object, or the cut can have moved the row. The hydrator says which chunks went with the row
  and which shard counts them, once. The node that sent the entry releases them in a task of its own. That goes on when the
  client leaves or the 10 s are over, and gives up after 10 minutes with an error in the log. The client waits for the release
  only within its 10 s: an object can have thousands of references, and it is gone before the first of them goes. *Limit:* if that node stops between the
  entry and the release, or takes a base from beyond the entry, the references stay counted and the chunks are never freed. Nothing is lost.
- *A flush* whose file went to another shard answers 503 (NFS: ask again), and the client's repetition goes to the right one.
- *Reference counts stay in S,* because S's log does not know which row holds which reference. A row says where its
  references are counted (`refs_in`); it says so in a base too, and through a later split. S must not be retired while a row
  names it.

**Reads.** A barrier that has waited for S asks its own store whether S has children, and waits for them too, until there is no
new one. A node with an old map thus cannot miss what was written in N. A confirmation that is still fresh carries the children as of
then. The reclaim sweep takes the list of shards again
after it has caught up, and frees nothing while a child is not hosted.

**If it stops halfway.** Before the cut: abort. After it: only forward, by whoever leads S, from the child record.

**Pause (I-O1, A-O1).** The lower half is not blocked. A write to the upper half waits from step 3 to step 6. Step 3 has 2 s, then
the split is aborted. A new leader starts the 2 s again, and a recovery round that gets too few answers can hold the leader up for 10 s. After the cut the wait has no bound of its own: it lasts as long as the control plane or N has no leader, or,
where S's leader does not lead the control plane, as the audit log has none: a forwarded command is recorded before it is proposed (I-A7). The
gateway waits up to 10 s and then answers 503. *As built:* a write that comes while the voters have stopped waits in the node that takes it, for the
cut or the abort (3 s at most), and is not offered to the voters. One that was on its way when they stopped can fail with 503. After the
cut the shard refuses by range, the gateway looks at its map every 100 ms, and sends the write to the shard that the map
names then. The refusal keeps its reason when the shard's leader is another node. All writes do this: objects, multipart
completions, directories, deletes and renames. A node that has the new map and not yet N's birth waits for that for 1 s. It sends an intent again under a new sequence only if it was refused before
anything was stored (the one exception to ADR-047 R3-4); a voter that did not answer counts as one that may have it.

*Limit:* a node creates N's two databases while it applies the reservation, and applies nothing else of the control plane until that is done.
Measured on one development machine with three servers: 1 s, and 2.7 s when its disk was slow. A request that has to confirm the control plane first (I-CS2: every delete)
then answers 503 after its 1 s. *Default, not built:* open and close such shards in a task of their own, in the order of the log.

**Maintenance.** A shard in maintenance refuses the begin and the cut, so its split is given up. N cannot be in maintenance before its
birth. A split that is cut goes on whatever the mode of S.

**What `SplitShard` answers.** It returns once the map has the split, `ABORTED` if the split was given up, and `DEADLINE_EXCEEDED`
after 18 s. The driver goes on after that. A second call for the shard is refused while the split is reserved. After that it is
accepted, and begins once S's log has ended the split before it.

**Not split:** a shard that is in no namespace's map, the bootstrap shard among them: nothing would route to the upper half
(escalation 2026-12-21). The control plane refuses it, and no longer keeps a list of such shards.

### 4. Persistent namespace shard map (I-L15)

The namespace-shard mapping MUST be stored in the control plane's Raft
group — never in process memory only.

#### Data model

```
NamespaceShardMap {
    namespace_id: String,
    tenant_id: OrgId,
    version: u64,                    // monotonically increasing on every mutation
    shards: Vec<ShardRange>,
    created_at: HLC,
    updated_at: HLC,
}

ShardRange {
    shard_id: ShardId,
    range_start: [u8; 32],
    range_end: [u8; 32],
    leader_node: NodeId,             // best-effort; may be stale
    state: ShardState,               // Healthy | Splitting | Merging | Retiring
}
```

#### Mutations

All mutations go through the control plane Raft group (single writer):

| Operation | Trigger | Atomicity |
|-----------|---------|-----------|
| `CreateNamespace` | Tenant admin | Creates N `ShardRange` entries + Raft groups |
| `SplitShard` | I-L6 ceiling or I-L11 ratio floor | Replaces 1 entry with 2 entries (original shrinks, new entry added) |
| `MergeShard` | I-L13 utilization (ADR-034) | Replaces 2 adjacent entries with 1 entry |
| `UpdateLeader` | Election, drain, rebalance | Updates `leader_node` on one entry |

All mutations increment `version`. Consumers (gateway, native client)
cache the map and refresh on version mismatch or cache-miss.

#### Distribution: pull-on-cache-miss

Gateways and native clients cache the `NamespaceShardMap` with a version
number. On a routing decision:

1. Hash the composition key → `hashed_key`
2. Look up `hashed_key` in the cached shard ranges
3. If cache miss (key not in any range) or write returns `KeyOutOfRange`:
   fetch the latest map from the control plane via `GetNamespaceShardMap` RPC
4. Update local cache

**Why pull, not push/watch:** pull-on-cache-miss is the simplest correct
mechanism. It adds one RPC on cold start and on topology changes (splits,
merges). A gRPC watch stream is a viable optimization for high-churn
workloads but adds complexity (stream lifecycle, reconnection, ordering
guarantees) without improving correctness. If monitoring shows excessive
cache-miss RPCs (>1/s sustained per gateway), add a watch stream as a
follow-on ADR.

**Authorization (ADV-033-9)**: `GetNamespaceShardMap` validates the
caller's mTLS identity against the tenant owning the namespace.
Gateways and clients serving tenant A cannot query shard maps for
tenant B. This prevents cross-tenant topology information leakage
(shard count, leader nodes, key ranges). Consistent with I-T1
(full tenant isolation).

### 5. Gateway routing

The gateway replaces the hardcoded `ShardId::from_u128(1)` with a
routing function:

```
fn route_to_shard(ns_map: &NamespaceShardMap, hashed_key: &[u8; 32]) -> ShardId
```

This is a binary search over the sorted `ShardRange` list. O(log N)
where N ≤ 64.

### 5a. Shard-side range validation (ADV-033-3)

`AppendDelta` MUST reject deltas whose `hashed_key` is outside the
shard's `[range_start, range_end)` with error `KeyOutOfRange`. This
is the enforcement point that makes pull-on-cache-miss safe: a stale
gateway cache sends a delta to the wrong shard → the shard rejects
it → the gateway refreshes its shard map → retries to the correct
shard. Without this validation, stale caches silently misplace data.

```
fn validate_key_range(shard: &ShardInfo, hashed_key: &[u8; 32]) -> Result<(), LogError> {
    if hashed_key < &shard.range_start || hashed_key >= &shard.range_end {
        Err(LogError::KeyOutOfRange { shard_id: shard.shard_id })
    } else {
        Ok(())
    }
}
```

This check is added to `AppendDelta` in `kiseki-log` (all store
implementations: `MemShardStore`, `PersistentShardStore`,
`RaftShardStore`).

### 6. Shard key hashing

Composition keys are hashed to `[u8; 32]` over the composition's
`(namespace_id, key)` tuple. This is the `hashed_key` in `DeltaHeader`,
and range routing uses it.

*Amended 2026-12-24 (I-V2, architect default).* The hash is the name's
lookup token (ADR-040 §D1.1), a MAC under a key of the tenant, not a plain
SHA-256: a delta's header is in clear, and a plain hash would let whoever
reads it confirm a guessed name (I-L7). Until then the code hashed the
object's id instead of its key, so what happened to one name was spread
over shards that have no common order, and nodes could disagree about it.

- All that is said about a name is in the shard of its token.
- An object without a name is routed by a hash of its namespace and id.
- What is said about an object later (a new version of the file, a delete,
  a rename, a migration of its chunks) uses the `hashed_key` of its Create,
  which the object's row keeps (ADR-040 rev 11), also when the object has
  lost its name.
- A rename between names of two shards is refused with `EXDEV` (I-L8). One
  within a shard leaves the file with the key of its old name. A split has
  to keep such a file's entries together with it (#223).
- A node routes only by a map (§1). While it has none for a namespace it
  refuses the write (503) and the client tries again; it never takes
  another shard. A node applies a namespace's map before it registers the
  namespace.
- The bootstrap namespace is the exception. All of it is in the bootstrap
  shard, it has no map, and the control plane refuses to create one: what was
  stored before would be in no shard of that map.
- A shard refuses a key outside its range before it acknowledges, an intent
  (ADR-047) as well as an append.
- A multipart upload has one name. A completion that is tried again under
  another is refused, because the first may be in the log.

### 7. Code changes required

*As built (2027-01-02): this is the list of 2026, and the code has moved since. The shard map is
in the control plane's Raft group, buckets begin and split as §1 to §3 say, and the gateway
routes by the map. Where it is today: `specs/architecture/enforcement-map.md`, I-L6 to I-L15.*

| File | Current state | Required change |
|------|--------------|-----------------|
| `kiseki-control/src/namespace.rs:34` | In-memory `RwLock<HashMap>` | Replace with Raft-backed `NamespaceShardMapStore` |
| `kiseki-control/src/namespace.rs:64-67` | Single shard creation | Create `initial_shards` Raft groups with uniform key ranges |
| `kiseki-log/src/auto_split.rs:107` | `initial_node: leader` (inherits from old shard) | Use I-L12 placement: fewest leaders for namespace, tie-break on `NodeId` |
| `kiseki-gateway/src/mem_gateway.rs:221` | Hardcoded `ShardId::from_u128(1)` | Route via `NamespaceShardMap` lookup |
| `kiseki-client/src/discovery.rs:18-35` | `ShardEndpoint` defined but unused | Wire `ShardEndpoint` into discovery response; populate from `NamespaceShardMap` |
| `kiseki-control` | No RPC for shard map | Add `GetNamespaceShardMap` RPC to `ControlService` |

### 8. Multi-Raft heartbeat batching and the 64-shard cap

The `shard_cap` of 64 exists because `kiseki-raft` does not batch
heartbeats (each Raft group sends its own heartbeats independently).
Per ADR-026, at 30 groups/node the heartbeat traffic is negligible
(78 KB/s on a 200 Gbps fabric). At 64 groups on a 3-node cluster
(all groups on all nodes), heartbeat overhead is still <0.001% of
fabric bandwidth.

**Decision:** keep the cap at 64 for now. When Multi-Raft heartbeat
batching (ADR-026 Strategy C) lands, the cap can be raised via
`shard_cap` configuration. No spec or invariant change needed — the
cap is a tuning parameter, not a correctness boundary.

## Consequences

### Positive
- Day-one write distribution across all cluster nodes
- Persistent routing: survives process restart
- Gateway routing is O(log N), N ≤ 64
- Compatible with existing `hashed_key` in `DeltaHeader`
- Pull-on-cache-miss is simple and correct

### Negative
- Initial namespace creation is heavier: N Raft groups instead of 1
- Control plane Raft group is on the write path for topology changes
  (not on data path — topology changes are rare)
- 64-shard cap limits maximum parallelism per namespace until
  heartbeat batching lands

### Neutral
- No change to data path performance (routing is local cache lookup)
- No change to Raft consensus protocol
- No change to chunk storage or encryption

## Amendment (2027-01-02): a split asks the members

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 16, 18 and 19 of `specs/implementation/phase-32-order.md`). Until then: every node opens the new shard, the begin waits for all that answer, and who decides reads its own replicas.

- **§3a.** The new shard gets the members of the old one. Only they open it, and the begin waits for them.
- **§3b.** The leader of the control plane asks the leader of each shard for its rows, bytes, rate and voters. A shard without an answer is left alone.
- **§3 (`I-L11`).** A node that is added counts for the ratio from the moment when it is `Active` (`I-N10`).
- **§1a.** A bucket needs room on the members of its shards, and not on every node for all of them.
