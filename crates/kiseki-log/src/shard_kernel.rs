//! Pure, zero-dependency shard lifecycle (`I-O6`, `F-O6`, `ADR-033`, `ADR-034`)
//! and consumer watermark GC (`I-L4`, `I-A4`) decision kernel used by
//! [`crate::shard`] and [`crate::watermark`].
//!
//! Verified whole-crate in place under Anneal Profile v1 (`lean-miri`-bridged
//! `CrateTheorem`).

/// Whether a shard encoded as [`crate::shard::ShardState::as_u8`] (`0..=6`)
/// accepts writes (`I-O6`, `F-O6`).
///
/// Codes: `0 = Healthy`, `1 = Election`, `2 = QuorumLost`, `3 = Splitting`,
/// `4 = Merging`, `5 = Retiring`, `6 = Maintenance`.
#[must_use]
pub const fn shard_code_accepts_writes(state_code: u8) -> bool {
    state_code == 0 || state_code == 3 || state_code == 4
}

/// Whether a shard encoded as [`crate::shard::ShardState::as_u8`] (`0..=6`)
/// is busy with an active split or merge (`F-O6`).
#[must_use]
pub const fn shard_code_is_busy(state_code: u8) -> bool {
    state_code == 3 || state_code == 4
}

/// Multi-consumer + audit log delta GC eligibility (`I-L4` & `I-A4`):
/// returns `true` iff `delta_seq` is strictly below every view watermark and
/// the audit watermark.
#[must_use]
pub const fn is_delta_gc_eligible(delta_seq: u64, wm_nfs: u64, wm_s3: u64, wm_audit: u64) -> bool {
    let min_views = if wm_nfs <= wm_s3 { wm_nfs } else { wm_s3 };
    let gc_boundary = if min_views <= wm_audit {
        min_views
    } else {
        wm_audit
    };
    delta_seq < gc_boundary
}

/// Whether a consumer at `consumer_pos` is stalled strictly more than
/// `threshold_behind` behind `max_pos` (`I-L4`).
#[must_use]
pub const fn is_consumer_stalled(consumer_pos: u64, max_pos: u64, threshold_behind: u64) -> bool {
    if max_pos <= consumer_pos {
        false
    } else {
        (max_pos - consumer_pos) > threshold_behind
    }
}

/// `I-CS1` / `I-L2`: Intent-ack quorum. `durable` copies (the local one
/// included) suffice iff they reach the configured `min_acks` AND a strict
/// majority of the shard's `voters`, so a `min_acks` below a majority
/// never acks on a minority. Exact unsigned arithmetic, no overflow.
#[must_use]
pub const fn intent_quorum_met(durable: u64, min_acks: u64, voters: u64) -> bool {
    if durable < min_acks {
        false
    } else if voters <= durable {
        true
    } else {
        (voters - durable) < durable
    }
}

/// `I-X3`: Whether a prune boundary `candidate` is admitted against one
/// voter: it moves the boundary forward (`current < candidate`) and does not
/// pass that voter's applied position, so pruning never discards a delta a
/// voter's composition store has not applied.
#[must_use]
pub const fn watermark_admits(candidate: u64, current: u64, voter_pos: u64) -> bool {
    if candidate <= current {
        false
    } else {
        candidate <= voter_pos
    }
}

/// `I-C2`: Whether a chunk's cluster row is tombstoned (released for
/// reclaim): exactly when its refcount is `0`. A chunk any composition or
/// pending intent references has a positive refcount, so it is never
/// released.
#[must_use]
pub const fn chunk_tombstones(refcount: u64) -> bool {
    refcount == 0
}

/// Whether a shard encoded as [`crate::shard::ShardState::as_u8`] (`0..=6`)
/// may start a split (`I-O6`, `ADR-034` §5, serving `I-L17`): only a
/// `Healthy` shard (code `0`) enters `Splitting`. Maintenance (`6`) admits
/// no new trigger (`I-O6`); a shard already splitting or merging is busy
/// (`ADR-034` §5); `Election`, `QuorumLost` and `Retiring` cannot take the
/// split's Raft writes.
#[must_use]
pub const fn split_admits(state_code: u8) -> bool {
    state_code == 0
}

/// The sequence number a shard assigns to its next committed delta
/// (`I-L3`, `I-L1`): `tip + 1`, saturating only at `u64::MAX`. Every apply
/// appends at a fresh sequence above every existing one, so no committed
/// delta is overwritten while the tip is below the maximum.
#[must_use]
pub const fn next_delta_sequence(tip: u64) -> u64 {
    if tip < u64::MAX {
        tip + 1
    } else {
        u64::MAX
    }
}

/// Whether a composition store that holds every delta through `applied` may
/// apply the one at `seq` next (`I-V2`, `I-CP1`): only the one that follows.
/// So the store is always the fold of the log up to its watermark, and no
/// delta is passed over or applied out of order.
#[must_use]
pub const fn hydrator_admits(applied: u64, seq: u64) -> bool {
    if seq <= applied {
        false
    } else {
        (seq - applied) == 1
    }
}

#[cfg(test)]
mod next_delta_sequence_tests {
    use super::{hydrator_admits, next_delta_sequence};

    #[test]
    fn only_the_delta_that_follows_is_admitted() {
        for (applied, seq, admitted) in [
            (0, 1, true),
            (41, 42, true),
            (u64::MAX - 1, u64::MAX, true),
            (41, 41, false),
            (41, 40, false),
            (41, 43, false),
            (0, 0, false),
            (0, u64::MAX, false),
            (u64::MAX, 0, false),
        ] {
            assert_eq!(hydrator_admits(applied, seq), admitted, "{applied} {seq}");
        }
    }

    #[test]
    fn the_next_sequence_is_above_the_tip_until_the_maximum() {
        assert_eq!(next_delta_sequence(0), 1);
        assert_eq!(next_delta_sequence(41), 42);
        assert_eq!(next_delta_sequence(u64::MAX - 1), u64::MAX);
        assert_eq!(next_delta_sequence(u64::MAX), u64::MAX);
    }
}
