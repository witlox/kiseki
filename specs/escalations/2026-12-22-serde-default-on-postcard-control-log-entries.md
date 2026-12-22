# `#[serde(default)]` on control-plane commands does not keep old Raft logs readable

**Status:** Open (architect). Raised 2026-12-22 by the I-CS2 adversary
review; the encoding was checked by reading the code. No reproduction yet.

## What is the case

- Control-plane Raft log entries are encoded `[1 byte: version][postcard]`
  (`crates/kiseki-raft/src/fjall_log_store.rs` `encode`/`decode`). The
  control store opens a `FjallRaftLogStore` (`cluster_control/store.rs:738`).
- Postcard is not self-describing. Its decoder reads every field of a struct
  or variant in order, and `#[serde(default)]` only applies when the format
  reports a field missing, which postcard never does.
- Four fields in `crates/kiseki-server/src/cluster_control/commands.rs`
  carry `#[serde(default)]` as if it gave back-compatibility:
  - `RecordSplit.new_members` (:69, D28g);
  - `SetPlacementPolicy.at_ms` (:124);
  - `SetWorkloadParams.at_ms` (:136);
  - `ShardRecord.members` (:347, D28g), which rides `CreateNamespace` and `RecordSplit`.
- Consequence: an entry written before a field was added fails to decode
  (`UnexpectedEnd`, or misaligned bytes) on replay, so a node cannot boot on
  a data dir that still holds one in its uncompacted log. In a mixed-version
  cluster, `AppendEntries` between versions mis-decode the same way.
- JSON snapshots (`state_machine.rs`) are self-describing, so the attribute
  does work there; only log entries are affected.

## Impact today

No production deployment exists, so the exposure is development data dirs
and any future rolling upgrade.

## What this blocked

I-CS2's D27b default wanted `read_staleness_pref_ms` replicated in
`NamespaceFidelity`, which rides `CreateNamespace`. It was withdrawn for this
reason; the preference is unreplicated and unset in production until a
versioned path exists.

## Wanted

An architect ruling on control-log evolution: either bump the version byte
and decode the old layout explicitly per version, or add new fields only as
new command variants. Then fix the four existing fields to match.
