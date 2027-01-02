# A snapshot build and a snapshot install can regress the persisted snapshot

**Status** (2027-01-02): **closed.** Merged as #482; test
`an_older_snapshot_never_replaces_a_newer_one`.

**Earlier status:** fixed in code (branch `fix/snapshot-persist-monotonic`,
2026-12-21). The interleaving was not reproduced against openraft. The
helper is tested under concurrent writers, and its check-and-write
atomicity is pinned by a deterministic test; that is tested, not proven.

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

## Log shards: exposed, and covered

- The fix's adversary review checked the log shards. Their build holds
  the shard's `inner` lock across `persist_snapshot`, while their install
  persists before taking it, so the two persists can interleave as here.
  The shared helper covers them.

## Fix

- `persist_snapshot` takes a process-wide lock per snapshot path, so two
  writes never share the temporary file.
- Under that same lock acquisition it reads the file's header and meta
  (never the image) and skips a write whose `last_log_id` index is below
  the file's.
- A file that is not a snapshot (`InvalidData`) is replaced. Any other
  read error fails the write, so a transient error on a newer file cannot
  let an older image replace it.
- Poison on these locks is recovered with a warning (`lock_or_warn`). They
  guard no data.
- The fix is in the shared helper, so it covers the audit group and the
  log shards together.
- Tests:
  - `an_older_snapshot_never_replaces_a_newer_one`;
  - `an_unreadable_file_is_replaced`;
  - `only_a_corrupt_file_is_replaced`: a short file is replaced, and a
    newer file the process cannot read is kept (skipped as root);
  - `the_age_check_and_the_write_are_atomic`: the test holds the path
    lock, a writer of 50 waits on it, and 200 lands; the writer must then
    skip;
  - `concurrent_writers_leave_the_newest_whole_image`: 8 threads, 200
    writes of 64 KiB.
- Mutants, all killed:
  - `snapshot-never-older`, the comparison removed;
  - `snapshot-writers-serialized`, the lock removed: 20 of 20 in the
    review, by the persist error the shared temporary causes;
  - `snapshot-check-under-lock`, the check moved before the lock, which
    survived 3 of 20 runs of the concurrency test before the atomicity
    test;
  - `snapshot-transient-error-fails`, every read error treated as
    replaceable.
- **Review (merge with follow-ups):** openraft's own guards make the
  skipped-install branch unreachable. Installs must exceed `committed` and
  the current snapshot, a build covers at most `applied`, and restart
  raises `committed` to the snapshot. A skipped build is what
  `on_building_snapshot_done` expects: it drops a stale meta and purges
  nothing.
- Remaining:
  - The caller-level interleaving through openraft is untested.
  - An equal-index write is untested; it is let through, harmlessly.
  - The lock map keeps one small entry per snapshot path for the life of
    the process.
  - Two processes sharing one data directory are a separate, pre-existing
    hazard.
