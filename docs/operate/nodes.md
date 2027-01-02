# Nodes

How to see what the nodes do, repair one, and take one out.

On this page `kiseki-admin` has its connection from the environment, with the certificate of a cluster administrator:

```bash
export KISEKI_CONTROL=node1.example.com:9100,node2.example.com:9100,node3.example.com:9100
export KISEKI_ADMIN_CA=ca.pem KISEKI_ADMIN_CERT=admin-alice.pem KISEKI_ADMIN_KEY=admin-alice.key
export KISEKI_ENDPOINT=http://node1.example.com:9090 KISEKI_ADMIN_TOKEN=…      # for what goes over HTTP
```

## See how they are

```bash
kiseki-admin status            # how many nodes answer, and SHARED DISK if there is one
kiseki-admin nodes             # each node
kiseki-admin shards            # each shard, and which node leads it
kiseki-admin drain status      # nodes that are being taken out, or are out
```

One node asks the others and answers for all. Which command goes which way is in the [Command Line](../reference/cli.md).

**How many nodes may be away?** One at a time, whatever the size of the cluster: a shard has three voters and needs two. Before you stop a second
node, the first has to be back and [caught up](#has-it-caught-up).

## Restart a node

```bash
sudo systemctl restart kiseki-server
```

Do that with one node at a time. Clients of it have to try again or go to another node; nothing steers them away before. Use `systemctl`, which sends
`SIGTERM`, before you reboot a machine: then the node ends its requests and syncs its disks.

### Has it caught up?

`/health` says only that the node has its key. Ask the node itself about each shard that `kiseki-admin shards` lists:

```bash
curl -s http://node3.example.com:9090/health
curl -s -H "Authorization: Bearer $KISEKI_ADMIN_TOKEN" \
  http://node3.example.com:9090/cluster/shards/<shard-id>/leader
```

It is back when, for every shard,

- `leader_id` is there, and `voters_change` is `false`;
- `small_objects_missing_upto` is `null`, and `composition_hydrator_halted` is `false`;
- `hydrator_applied_seq` and `last_committed_seq` are about what another node answers to the same question.

A node that comes back from a **power loss** takes longer: what it says does not count until the shard's leader has heard from all voters, as it may have lost the
last writes. So wait for it, too, before you touch the next one.

## A node that lost its disk

Also for a broken machine that you replace: the new one gets **the same name, the same number and the same settings**.

1. Stop the service, if it runs.
2. Empty **the whole** data directory, and the directory `kiseki` on every mount that `KISEKI_DEVICE_TAGS` names. The data disks
   (`KISEKI_RAW_DEVICES`) can stay as they are: what no record names is free space.
3. Put the certificate and its key in place. If the key is lost, make a new one: with empty directories that does no harm.
4. Start the service.

The others notice that its disk is another one. They take the old member out of each group, and take the node in again when it has caught up. Until then it does not vote,
and what it says does not count. Lost copies and pieces of files are made again from the other nodes.

- **Wait for it before you stop another node.** In a cluster of three every write needs both other nodes until then.
- **Never empty only a part.** If the log of one group is gone and the rest is there, the node refuses to start and names the directory.
- **If half of a group's voters or more lost their disks at the same time, the group stays closed.** Kiseki does not go on without them, because
  confirmed writes may be on them only. There is no command for it.

A single broken data disk is another matter: see [Disks](disks.md#take-a-disk-out).

## Take a node out

A drain takes a node out of the cluster **for good**, alive or dead. Do not drain a node to upgrade or repair it.

```bash
kiseki-admin drain 3              # the number of the node
kiseki-admin drain status
kiseki-admin drain cancel 3
```

1. It is refused if too few nodes would be left: 3 in a cluster of 3 to 5, and 6 from 6 nodes on. So a cluster of exactly 3 or 6 cannot
   drain one. It is refused as well for a node that drains already or is out.
2. In every shard another node that has caught up becomes a voter in its place, and then the node leaves the shard. A shard keeps at least 3 voters all the time. They go one after the
   other, or in a cluster of 20 and more nodes one for each ten nodes that stay.
3. The pieces of files that it has are made on other nodes.
4. Its state becomes `Evicted`, and its process ends.

- Clients can use the node all the time.
- A drain that moves nothing for 30 minutes (`KISEKI_DRAIN_TIMEOUT_SECS`) is given up. What it has moved stays moved. `drain cancel` does the same at once.
- **Leave the node in `KISEKI_RAFT_PEERS` until its process has ended.** Then take it out of the list on every node, whenever that suits. Until you do, nothing is wrong. Any other
  difference from the list of the first start stops a production node at its start.
- If the node is dead, drain it soon. Until then its copies are missing, and the logs of the shards grow for it.
- The evicted node gives up its vote in the control plane and the audit log about 15 seconds after it has ended. That needs a majority of the nodes that vote now. So of four
  nodes take out one, wait until it has ended, and only then is the failure of another one survived. If you drain several, each one waits until the one before it has given up its vote,
  and until the voters that answer are a majority without it. The leader of the control plane says in its log what it waits for.
- Begin and cancel no drain while the nodes have [different versions](upgrades.md).

## Forcing a dead node out

A dead node leaves a shard without loss if all other voters of the shard answer and none of them has lost writes. If one of them is away too, or came back from a power loss and is not complete yet,
the drain waits. It can wait for ever, and meanwhile the shard may refuse deletes and reads that need the latest write.

If the other node cannot be brought back, two cluster administrators together can force the dead one out.

> **Writes that clients were told are safe can be lost by this**: those that only the dead node and the missing ones have.

```bash
kiseki-admin drain 3
kiseki-admin drain force 3 --reason "mainboard burnt, no spare"      # the first administrator
kiseki-admin drain force status                                      # shows the number of the request
kiseki-admin drain force approve 118                                 # the second one
kiseki-admin drain force refuse 118                                  # or this
```

- The certificates say who you are. Who asks cannot approve. Names that differ only in upper and lower case or in spaces are the same person.
- The request shows for each shard which voters may have lost writes and which do not answer. The second administrator sees this before the question. If more is
  known to be missing by then, the approval is refused and somebody has to ask again. Each shard is looked at once more before anything of it is given up.
- A request that nobody answers ends after an hour, and an approval holds for an hour. Any cluster administrator can refuse, also after an approval. Cancelling the drain ends
  the request. What was given up by then does not come back.
- Each shard takes 35 to 40 seconds, and up to 35 more if a node that is away swallows connections instead of refusing them.
- It is refused if the clocks of the nodes that answer differ by more than 20 seconds; the log names the node.
- A shard without a majority of voters that answer cannot be helped by this. The request lists it.
- The request, the answer and each step that can lose something are in the audit log before they are done, with both names and the reason. "Not finished" means that writes may be lost and the
  node is not out yet; it is tried again while the approval holds. The tenant whose shard it is finds in its own trail what happened, without the names and the reason.

## Adding a node

**Not possible in production.** The nodes that were there before refuse to start with a longer `KISEKI_RAFT_PEERS`: the members of the audit log are fixed at the first start.
Begin with [as many as you will need](../install/planning.md#how-many-storage-nodes). If you need more, set up a second, larger cluster and copy the data with S3 tools.

Under `KISEKI_PROFILE=dev` or `test` it goes, with a warning: start the new node with a number of its own, and restart the others one after the other with the same longer list. Finish the round: a node with the shorter list cannot
reach the new one, and finds one piece less of some files. Then

- the new node keeps pieces of new files for the others. Nothing that was there before is moved to it;
- it does not join the existing shards, so it answers S3 and NFS with 503. Send clients to the older nodes;
- from the sixth node on new files are stored as EC 4+2. Older ones keep their three copies.
