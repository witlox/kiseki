# ADR-006: Inline Data Threshold

**Status**: Accepted
**Date**: 2026-04-17
**Context**: Escalation point 6, analyst session

## Decision

Delta payloads may carry inline data up to **4096 bytes** (4KB).

Data below this threshold is encrypted and stored directly in the delta
payload. No separate chunk write occurs.

## Rationale

- Small files (symlinks, xattrs, tiny configs): avoid chunk overhead
- DeltaFS validated this pattern at scale (inode metadata with inline data)
- 4KB aligns with filesystem block size and NVMe sector size
- Raft replication cost per delta increases slightly but acceptably
  (4KB payload vs ~200 byte metadata-only delta)
- Standard practice: ext4, Btrfs, XFS all support inline data

## Threshold selection

| Threshold | Raft cost | Use cases captured | Chunk overhead saved |
|---|---|---|---|
| 1KB | Minimal | Symlinks, xattrs | Low |
| **4KB** | Acceptable | Small files, metadata, configs | Moderate |
| 8KB | Noticeable | More files inline | Higher but Raft fan-out increases |
| 64KB | Significant | Too much data in the log | Raft becomes bottleneck |

4KB is the sweet spot: captures the majority of metadata-only operations
without overloading Raft replication.

## Consequences

- Configurable per cluster (system-level setting, not per-tenant)
- Compaction must handle deltas with inline data (encrypted payload may
  be larger than metadata-only deltas)

## Amendment (2026-12-14) — this ADR's 4 KB is superseded, and it is miscited for two other numbers

Recorded during a documentation-coherence sweep. Nothing here changes a
decision; it records conflicts that already existed unmarked.

**1. The 4 KB value is superseded in practice, with no supersession note.**
ADR-030 (Accepted) makes the threshold *dynamic* and its 2026-05-31
amendment sets a **16 KB default**; ADR-024 (Accepted) §"Defaults" records
`inline_threshold = 16 KB` and `inline_ceiling = 64 KB`, deferring the
formula to ADR-030 §3. Two later Accepted ADRs therefore override this
one's central number while this ADR still reads as current.

**This includes a reversal that must not pass silently:** the Options
table above rejects **64 KB** with the rationale "Raft becomes bottleneck",
and ADR-024 now adopts 64 KB as the hard `inline_ceiling`. The earlier ADR
wins by default under this project's precedence rule, so one of two things
must happen — either ADR-024/030 carry an explicit, reasoned supersession
of that rejection, or the ceiling returns to a value this ADR's analysis
supports. **Unresolved; escalate rather than quietly keeping both.**

**2. This ADR is cited as the authority for 8 KiB, which it declined.**
Four documents cite "default 8 KiB, ADR-006" — `specs/ubiquitous-language.md`
("Inline op"), ADR-042 §`put_object`/`get_object`, `specs/assumptions.md`
A-NG5 (marked **Validated**), and `specs/invariants.md` I-NG9. The Options
table above lists 8 KB and does **not** select it; this ADR selects 4096
bytes.

The underlying error is that **two different thresholds share one name**:

| Threshold | Governs | Authority | Value |
|---|---|---|---|
| Delta inline-data threshold | how many payload bytes ride *inside a Raft delta* | **this ADR**, I-L9, ADR-030 | 4 KB here; 16 KB default / 64 KB ceiling per ADR-024/030 |
| Native-gateway inline-op threshold | payload size above which a client switches from *unary RPC to streaming* | **ADR-042**, I-NG9, A-NG5 | 8 KiB |

These are unrelated mechanisms — one is a storage/replication decision, the
other a wire-protocol framing decision. The four citations above belong to
the second row and must point at ADR-042 / I-NG9, not here. Until they are
repointed, "the inline threshold" is ambiguous in every document that uses
the bare phrase.
