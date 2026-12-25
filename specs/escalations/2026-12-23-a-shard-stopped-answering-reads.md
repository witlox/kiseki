# A shard stopped answering reads and did not recover

**Status** (2026-12-23): **two causes are found and fixed** ("The deadlock" and
"The same deadlock through another lock", below). The first was made to happen on a
real cluster and is gone with the fix; the second was found by reading. Either
explains every observation. Which one this sighting was cannot be shown, so #548 stays open
until the full suite has run without it for a while.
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

## The deadlock (2026-12-23)

Found because the full suite in CI stopped twice in three runs at the volume scenario
(GH #255): one of three shard leaders went silent and its writes were never answered.

1. A loop in `runtime.rs` (ADR-030, every 60 s) reads a shard's state, which gives the
   state lock to the next in line. If that is a task of the same runtime, tokio runs
   it next **on the same worker**, and no other worker may take it over.
2. The loop then calls `submit_shard_config`, which blocks that worker until a Raft
   commit is applied (`RaftShardStore::run_blocking`).
3. Applying needs the state lock. It belongs to a task that cannot run. The shard
   never applies anything again, while its heartbeats go on.

It needs a new inline threshold for a shard led here at the moment another task waits
for its state. The loop is as old as ADR-030. The reclaim sweep of the I-C2 branch, also
every 60 s from the start of the node, waits for the same lock and made it likely.

- *Shown on a cluster:* the server from before the fix with both loops at 1 s hangs in
  the volume scenario; the stack of the stuck worker is
  `run_main → submit_shard_config → JoinHandle::join`.
- *Fixed:* `run_blocking` tells tokio that the worker blocks (`block_in_place`), so its
  tasks move to another one. It covers splits and merges from the admin service too.
- *Test:* `a_blocking_call_lets_the_next_in_line_for_the_state_run` fails every time
  without it.

## The same deadlock through another lock (2026-12-23)

Found by the adversary review of the first fix, by reading; not reproduced.

1. The view stream processor (`runtime.rs`, every 100 ms) held the write lock of the view
   store while it waited for the bootstrap shard's log, and so for its state lock.
2. Every gateway read takes the view store's lock on a worker, blocking it.
3. A GET that had just given the state lock to the next task of its worker, and then
   blocked on the view store, waited for the processor. The processor waited for the state
   lock, which belonged to that task, and no other worker could run it.

- *Fixed:* the processor takes the lock to read a view's position and to advance it, and
  never while it waits for the log (`TrackedViews`). Reads also no longer wait while the
  log is slow.
- *Test:* `a_reader_does_not_wait_for_the_log`; mutant `view-store-held-while-polling`, KILLED. No test covers
  the loop in `runtime.rs` itself, but the task it runs in no longer compiles with a guard held across the wait.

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

**One silent peer is enough to stop a node** (review of #534, run on a real
openraft leader). A leader that steps down waits, inside its main loop, for the
replication calls it has in flight (`core/raft_core.rs`, `close_replication`).
Without a limit it never votes, appends or ticks again, and is then a silent peer to
the next leader. This is a candidate, not the cause: such a node sends no
heartbeats, and heartbeats were seen.

- *Fixed:* a replication call ends after 1 s plus 1 s per MB sent, so a small one
  ends within the shortest election timeout (1.5 s) and a slow link still gets a
  32 MiB batch across. A snapshot gets 120 s plus the same. After that the
  connection is dropped and the call is sent again. A leader that steps down with a
  large batch in flight to a silent peer still waits up to about 33 s.
- *Fixed, found next to it:* openraft drops a heartbeat after 500 ms, and the
  client kept its connection. The next heartbeat then read the previous one's
  reply. A `ReadIndex` round opens a new connection, so no read was confirmed by
  such a reply. Votes use a pool that already discards the connection of a call
  that was dropped.
- *Fixed, made by the previous point and found in review:* each heartbeat dropped
  that way takes its connection along, and the server kept serving it. A shard that
  never answers filled the 256 connections a peer may have in about two minutes, and
  shut out every other shard. The server now ends a Raft call when its client goes.
- *Fixed, older, found in review:* a follower whose Raft had stopped on a storage
  error sent that error as a reply, and the leader read it as "stored up to index 1
  of term 0". It could not commit anything. It is now a failed call.
- *Not explained:* why a follower would leave a reply out.
- *Owed:* a peer that vanishes without closing keeps its connection (no keepalive or
  read limit on the server); `AuxMuxPool::rpc_raw` has no limit of its own, and
  `seal_and_gather` and `fetch_shard_base_page` set none where they call it; the
  snapshot call ignores openraft's cancel signal.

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

## Seen again, maybe (2026-12-25)

Run 51780591347, second attempt (PR #594): GH #255's second write step hung for 16 minutes, until the job's limit, after one of the six nodes was
killed. The five others went on logging, mostly failed heartbeats to the dead one. No request's answer is known, as the step reports only at its
end, and no stacks were taken. The merge scenario before it had failed too, with `GetShard` answering NotFound. Not repeated: the same commit
passed on GitHub afterwards, and three runs on four cores passed here. The step can also be this slow without a stuck shard, if every
write runs into its 60 s limit; the two cannot be told apart from the logs.

The step now ends at the first write that failed for good and names the node that was asked, so a repeat fails with a message instead of the job's limit.

## Next step

None is planned. If it shows again: keep the cluster, and read its thread stacks
before stopping it. Close this after the fix has been in the full scenario runs for
a month without a repeat (2027-01-25, counted from the sighting above).
