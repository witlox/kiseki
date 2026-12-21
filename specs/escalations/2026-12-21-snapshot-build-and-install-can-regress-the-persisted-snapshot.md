# A snapshot build and a snapshot install can regress the persisted snapshot

**Status:** open, not reproduced (2026-12-21). It is next in the
programme after 2d-1.

**Found by:** the adversary review of D29a 2d-1 (PR #481), from source
reading. It predates 2d-1, which neither caused it nor widened it.

## What is wrong

- `kiseki_raft::snapshot_file::persist_snapshot` writes one fixed temp
  file (`path.with_extension("snapshot.tmp")`), then renames it over the
  snapshot. It never looks at what the file already holds.
- Three callers use it:
  - the audit state machine's `build_snapshot` and `install_snapshot`
    (`kiseki-audit/src/raft/state_machine.rs`);
  - the log shards' state machine (`kiseki-log/src/raft/state_machine.rs`).
- openraft 0.10.0-alpha.21 runs `build_snapshot` in a spawned task
  (`core/sm/worker.rs`). It handles an installed full snapshot on the
  worker without waiting for that task. `engine_impl.rs` says outright
  that a newer snapshot may be installed while a build runs, and it
  drops the older one in memory only.

## Failure scenarios

- **Regression, which loses entries (I-A1, and I-L durability for log
  shards):**
  1. A follower starts building at index N.
  2. A leader's snapshot at M > N is installed and persisted. openraft
     purges the log up to M.
  3. The build finishes and persists N over M.
  4. On restart the node has snapshot N and a log that starts at M+1.
     Entries N+1..M are gone.
- **Torn file:** if the two writes overlap, `File::create` truncates the
  shared temp file under the other writer, and a mixed file is renamed
  into place. The next start fails with `InvalidData`. That fails closed,
  but the node does not come back.

## What a fix must do

- **Never replace a snapshot with an older one:** compare the incoming
  meta's `last_log_id` with the file's, and skip an older write.
- **Use a temp file per write**, or serialize the writers, so two writes
  cannot share one temp file.
- Write the test first: two concurrent persists, at N and then M > N,
  must leave M on disk in either order.
- A mutant that drops the comparison must fail that test.

## Not yet known

- Whether the log shards' build path can overlap an install the same
  way; it shares the helper.
