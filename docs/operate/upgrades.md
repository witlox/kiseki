# Upgrades

How to bring a new version to a cluster, and what cannot be taken back. **Read the [release notes](../reference/release-notes.md) first**: they say which of the two ways the release needs.

| Way | For | Clients |
|---|---|---|
| [All nodes stopped](#all-nodes-stopped) | every release, unless its notes say that node by node is possible | wait |
| [Node by node](#node-by-node) | releases whose notes allow it: they change neither what is on the disks nor what the nodes say to each other. **Not from an earlier version to this one** | go on |

**There is no way back unless the notes say so.** An older program may not read what a newer one has written, and there is no backup that would bring the old state back.

## Before you begin

- `kiseki-admin status` shows all nodes, and `kiseki-admin shards` a leader for every shard.
- No [drain](nodes.md#take-a-node-out) is under way, and no split or merge: `kiseki-admin shards by-itself off` stops new ones.
- Keep the old programs at hand, and the log of the keyservers: each has to say `this member has a vote in both key groups`.

## The order

**Storage nodes first, and then the keyservers**, one of these at a time.

## All nodes stopped

1. `kiseki-admin maintenance on`, and wait until it comes back. Unmount clients, or let them wait.
2. Stop `kiseki-server` on all nodes.
3. If you want to be able to go back: [copy the disks](backup.md#copying-the-disks-of-a-stopped-node) of all nodes now.
4. Replace `kiseki-server` and `kiseki-admin`. Look whether the unit or the settings have changed in [`examples/`](https://github.com/witlox/kiseki/tree/main/examples).
5. Start all nodes. A cluster needs a majority to answer.
6. Look at the log of each: `journalctl -u kiseki-server -b`. Then `kiseki-admin status` and `kiseki-admin shards`.
7. `kiseki-admin maintenance off`, and `kiseki-admin shards by-itself on` if you turned it off.
8. Upgrade the keyservers as below, and then the clients.

## Node by node

1. Do **not** drain the node: a drain is for good.
2. Stop it, replace the program, start it.
3. Wait until it has [caught up](nodes.md#has-it-caught-up).
4. Go to the next one. Two nodes down at a time stop a cluster of three.

While the versions differ, begin and cancel no drain, and use nothing that is new. No shard is split or merged by itself meanwhile.

## The keyservers

1. Stop one, replace `kiseki-keyserver`, start it.
2. Wait until it logs `this member has a vote in both key groups`.
3. Go to the next one. **Never stop or empty a second one before the first has its votes again.**

This version's keyservers refuse the data of earlier versions, which had no slots for keys. Each of them has to start once with an empty data directory and get everything from the others: one at a time, and only if there are at least three.
**With a single keyserver, or all at once, that loses all data of the cluster.** [How](../secure/keys.md#when-a-keyserver-does-not-start-because-of-its-slots).

A key is destroyed only once all keyservers have a version that can destroy keys.
`keys rotate-tenant` and `keys status --tenant` need all keyservers upgraded too: an older one that leads does not know them.

## What needs all nodes upgraded first

An older node cannot follow the cluster's log beyond a command that it does not know, and then **stops taking part**. So upgrade all nodes before anybody uses one of these for the first time, and do not go back to a version without it afterwards:

| What | Also |
|---|---|
| `tenant create-org` | |
| `maintenance on` | |
| `shard merge`; `shards by-itself`, `limits`, `merges`, `keep`, `bounds` | |
| `quota set` | all mounts. An older mount gives up after 30 seconds and loses what it has not sent |
| `compression on` | an older node cannot read what is stored compressed |
| `keys retire`, `keys destroy` | all keyservers |
| `own-key` | |
| `client-keys` | the clients that decrypt |
| `operation-records pipeline`, `limits`, `hold` | After a pipeline is on, an older version would remove records that its receiver never got. Issue no certificate with `OU=audit-receiver` before |
| Leases on files in the native API | |

## What can go wrong

| What you see | What to do |
|---|---|
| A node does not start and names a file of an old version, such as `views.redb` | The data is of a version that cannot be brought over. Go back to the old program, or start the node [with empty disks](nodes.md#a-node-that-lost-its-disk), one node at a time |
| `(I-CP-Move)` | The place for metadata or small files has changed: [Disks](disks.md#a-node-does-not-start-because-a-place-has-changed) |
| A node ends again soon after the start, or its shards stay behind | It may not know a command that is in the log. It needs the same version as the others |
