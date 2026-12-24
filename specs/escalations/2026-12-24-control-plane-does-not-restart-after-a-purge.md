# The control plane does not restart once its log was purged

**Status:** open, implementer. Raised by the second adversary review for I-V2
(2026-12-24). Severity high: availability of the whole cluster, and loss of
the control-plane state if every node restarts. Older than the review.

**Found by:** reading Kiseki's and openraft's code (`0.10.0-alpha.21`). Not
reproduced yet.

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

The control plane does the same. Whether the key manager's group has the
defect as well is to be checked with it.
