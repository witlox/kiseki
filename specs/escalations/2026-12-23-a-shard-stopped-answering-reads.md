# A shard stopped answering reads and did not recover

**Status** (2026-12-23): **open, cause unknown.** Seen once in 8 runs.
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

## Next step

Read the committer's round and the read index path for a wait without a time
limit, then repeat the stress run on the unmodified build until it shows or 50
runs pass. Default: this comes before the next lemma, because every read, delete
and NFS request now goes through that path.
