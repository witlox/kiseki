# The control plane does not restart once its log was purged

**Status:** resolved 2026-12-24. Raised by the second adversary review for I-V2
(2026-12-24). Severity high: availability of the whole cluster, and loss of
the control-plane state if every node restarts. Older than the review.

**Found by:** reading Kiseki's and openraft's code (`0.10.0-alpha.21`), then
reproduced by a unit test on the real store: "Cannot re-apply logs: need logs
from index 0, but purged up to T1-N1.3".

## What is wrong

- `ControlStateMachine` (`crates/kiseki-server/src/cluster_control/state_machine.rs`)
  is in memory. Its snapshot is built from that memory and never written to disk.
- openraft takes a snapshot every 4000 entries (`KISEKI_RAFT_SNAPSHOT_LOGS`) and
  then purges the log behind it, except for the last 1000.
- After a restart the state machine is empty and has no snapshot.
  `get_initial_state` needs the purged entries and returns "Cannot re-apply
  logs", and the node does not boot.
- One node could be rebuilt from the others. If all restart, the shard maps,
  retention holds, drains and access requests before the purge are gone.

The log shards had the same defect (#372) and the audit group too (D29a-i).
Both write the snapshot with `kiseki_raft::snapshot_file` before the purge.

## Resolution

The control plane does the same (`<data dir>/raft/cluster_control.snapshot`).

A second half was hidden by the first. Installing a snapshot filled the shard
maps and registered the namespaces, and did not create the shards' Raft groups
on the node; only applying the commands did. A node restored from a snapshot
would have had the maps without the shards, and so had a running node that
caught up by one. Installing now does what applying the commands would have
done, the shards split off the bootstrap shard included, and in the same order:
the state first, then the maps, then the hooks. The adversary review found that
the first version ran the hooks before the state was set. A node that got a
snapshot while it was still booting could then have missed a namespace or a
shard's hydrator until its next restart, because the runtime attaches the
hook's parts and then reads the state.

The review also found that the runtime started no hydrator after a restart for
the shards split off the bootstrap shard: it read only the namespaces' maps
(older, also after a log replay). It reads the unmapped shards now.

Tests: `a_restart_after_a_purge_brings_everything_back`,
`an_installed_snapshot_is_there_after_a_restart`,
`installing_a_snapshot_does_what_its_commands_would_have`. Mutants:
`I-L15-snapshot-*`, `I-L15-installed-snapshot-not-kept`,
`I-L15-hook-before-the-state`, `I-L15-split-shard-*`. The key manager's group is not affected:
it never takes a snapshot (`SnapshotPolicy::Never`), so nothing is purged.

Not covered: no cluster scenario purges the control log, because openraft keeps
the last 1000 entries.

**Older than this fix:** a node rebuilt on an empty disk is a voter without its
log. See `2026-12-24-a-voter-that-lost-its-disk-still-votes.md`.
