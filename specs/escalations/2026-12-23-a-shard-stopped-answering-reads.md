# A shard stopped answering reads and did not recover

**Status** (2026-12-23): **open.** Seen once in 8 runs. A fault that can cause
most of it is found and fixed (below); that it was the cause is not shown.
**From**: adversary (second pass on I-V5)
**Clause**: (P), progress. No wrong answer was seen.

## What was observed

- Three nodes on one machine, debug build with the mutant
  `I-V5-delete-unfloored`, after a stress run of 1,024 DELETEs (up to 64 at a
  time) and 100 PUT, DELETE, PUT sequences.
- After 15 s idle, a GET on any of the three nodes answered 503, "read index:
  none for shard ...0001". It still did about 10 minutes later.
- A PUT on the leader hung for more than 12 s. PUTs on the followers answered 200.
- Raft heartbeats went on. The leader's committer showed one round in flight,
  and its gathering of intents had stopped.
- Seven other runs, six unmodified and one with a later fix, did not show it.
  The mutant only removes a wait, so the reviewer suspects an older fault. That
  has not been shown. No thread stacks were taken.

## Consequence if it is real

A shard that needs a restart to serve reads again. Nothing acknowledged was seen
lost.

## Found by reading (2026-12-23)

`TcpNetwork::append_entries` had no time limit. openraft's documentation says it
ends a call that takes too long, and it does for heartbeats, votes and `ReadIndex`
rounds, but not for replication (`replication/mod.rs`, 0.10.0-alpha.21). One reply
that never came stopped replication to that peer for good, while heartbeats went
on. With both followers in that state nothing commits: a PUT on the leader hangs, a
round stays in flight, and reads that need the leader answer 503. Followers still
answer 200, because a decoupled write needs only their intent stores.

- *Fixed:* 10 s for a replication call and 120 s for a snapshot. After that the
  connection is dropped and the call is sent again.
- *Fixed, found next to it:* openraft drops a heartbeat after 500 ms, and the
  client kept its connection. The next heartbeat then read the previous one's
  reply. A `ReadIndex` round opens a new connection, so no read was confirmed by
  such a reply. Votes use a pool that already discards the connection of a call
  that was dropped.
- *Not explained:* why two followers would both leave a reply out.

## Tried to repeat it (2026-12-23)

109 rounds over four runs, three of them side by side, on the build before this
fix: each round 256 PUTs, 256 DELETEs (128 at a time) and 20 PUT, DELETE, PUT
sequences, then a read on every node that needs the leader. Every node answered
within 1.4 s in 106 rounds, and after 5.1, 5.4 and 7.7 s in three. Those three were
at the same moment, one in each of the clusters running side by side, while a
compiler was loading the machine: heartbeats went unanswered for 500 ms, leaders
changed, and the clusters recovered. So openraft does drop heartbeats in practice,
which is what the second fix is about. The shard that stays stuck was not seen
again, so its cause is not shown, and the fixes rest on their two unit tests.

## Next step

None is planned. If it shows again: keep the cluster, and read its thread stacks
before stopping it. Close this after the fix has been in the full scenario runs for
a month without a repeat (2027-01-23).
