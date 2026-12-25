//! Two rules of the first merge design (ADR-034 §2, replaced by §2a): the
//! ratio floor, and the order of two deltas with one key.
//!
//! Nothing in the server calls them. A merge copies no delta, so there is
//! nothing to interleave; it is made in `raft::state_machine` (`begin_merge`,
//! `join`), and the control plane checks the floor.

use std::cmp::Ordering;

use kiseki_common::ids::ShardId;
use kiseki_common::time::HybridLogicalClock;

/// Check whether merging two shards would violate the ratio floor.
///
/// The ratio floor (I-L11) requires that after the merge, the ratio
/// `resulting_shard_count / node_count >= ratio_floor` still holds.
///
/// Returns `true` if the merge is allowed, `false` if it would violate
/// the floor.
#[must_use]
pub fn check_merge_ratio(shard_count: u64, node_count: u64, ratio_floor: f64) -> bool {
    if let (Ok(shards_u32), Ok(nodes_u32)) = (u32::try_from(shard_count), u32::try_from(node_count))
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let ratio_milli = (ratio_floor.max(0.0) * 1000.0).round() as u32;
        return crate::split_merge_kernel::can_merge_post_ratio_milli(
            shards_u32,
            nodes_u32,
            ratio_milli,
        );
    }
    if node_count == 0 {
        return false;
    }
    let after_merge = shard_count.saturating_sub(1);
    #[allow(clippy::cast_precision_loss)]
    let ratio = after_merge as f64 / node_count as f64;
    ratio >= ratio_floor
}

/// Determine the ordering of two deltas from different shards during
/// merge interleave (ADV-034-6).
///
/// When two deltas have identical HLC values, the delta from the shard
/// with the lower `ShardId` is ordered first. This produces a
/// deterministic and reproducible total order.
#[must_use]
pub fn merge_ordering_tiebreak(
    hlc_a: &HybridLogicalClock,
    hlc_b: &HybridLogicalClock,
    shard_a: ShardId,
    shard_b: ShardId,
) -> Ordering {
    let (hi_a, lo_a) = shard_a.0.as_u64_pair();
    let (hi_b, lo_b) = shard_b.0.as_u64_pair();
    match crate::split_merge_kernel::merge_tiebreak_order_code(
        hlc_a.physical_ms,
        hlc_a.logical,
        hlc_a.node_id.0,
        hi_a,
        lo_a,
        hlc_b.physical_ms,
        hlc_b.logical,
        hlc_b.node_id.0,
        hi_b,
        lo_b,
    ) {
        0 => Ordering::Less,
        1 => Ordering::Equal,
        _ => Ordering::Greater,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::ids::NodeId;

    // --- Merge ratio floor (log.feature @unit: "Merge refused when ratio floor would be violated") ---

    #[test]
    fn merge_refused_when_ratio_floor_violated() {
        // 5 shards on 3 nodes -> ratio = 5/3 ≈ 1.67 (above floor).
        // After merge: 4 shards on 3 nodes -> ratio = 4/3 ≈ 1.33 < 1.5.
        assert!(
            !check_merge_ratio(5, 3, 1.5),
            "merge should be refused: 4/3 < 1.5"
        );
    }

    #[test]
    fn merge_allowed_when_ratio_stays_above_floor() {
        // 6 shards on 3 nodes -> ratio = 6/3 = 2.0.
        // After merge: 5 shards on 3 nodes -> ratio = 5/3 ≈ 1.67 >= 1.5.
        assert!(
            check_merge_ratio(6, 3, 1.5),
            "merge should be allowed: 5/3 >= 1.5"
        );
    }

    #[test]
    fn merge_refused_with_zero_nodes() {
        assert!(
            !check_merge_ratio(5, 0, 1.5),
            "merge should be refused with zero nodes"
        );
    }

    #[test]
    fn merge_at_exact_floor_is_allowed() {
        // 7 shards on 4 nodes -> after merge: 6/4 = 1.5 == floor.
        assert!(
            check_merge_ratio(7, 4, 1.5),
            "merge at exact floor should be allowed"
        );
    }

    // --- HLC tie-break (log.feature @unit: "Merge HLC tie-break produces deterministic order") ---

    #[test]
    fn hlc_tiebreak_lower_shard_id_first() {
        let hlc = HybridLogicalClock {
            physical_ms: 5000,
            logical: 42,
            node_id: NodeId(1),
        };
        let shard_lower = ShardId(uuid::Uuid::from_u128(1));
        let shard_higher = ShardId(uuid::Uuid::from_u128(2));

        // Same HLC -> lower ShardId should come first.
        let ordering = merge_ordering_tiebreak(&hlc, &hlc, shard_lower, shard_higher);
        assert_eq!(ordering, Ordering::Less);

        // Reversed args -> higher ShardId should come second.
        let ordering = merge_ordering_tiebreak(&hlc, &hlc, shard_higher, shard_lower);
        assert_eq!(ordering, Ordering::Greater);
    }

    #[test]
    fn hlc_tiebreak_deterministic_and_reproducible() {
        let hlc = HybridLogicalClock {
            physical_ms: 5000,
            logical: 42,
            node_id: NodeId(1),
        };
        let shard_f1 = ShardId(uuid::Uuid::from_u128(100));
        let shard_f2 = ShardId(uuid::Uuid::from_u128(200));

        // Run multiple times to prove determinism.
        for _ in 0..100 {
            let ordering = merge_ordering_tiebreak(&hlc, &hlc, shard_f1, shard_f2);
            assert_eq!(
                ordering,
                Ordering::Less,
                "lower ShardId must always come first"
            );
        }
    }

    #[test]
    fn hlc_ordering_dominates_when_different() {
        let hlc_earlier = HybridLogicalClock {
            physical_ms: 4000,
            logical: 0,
            node_id: NodeId(1),
        };
        let hlc_later = HybridLogicalClock {
            physical_ms: 5000,
            logical: 0,
            node_id: NodeId(1),
        };
        let shard_higher = ShardId(uuid::Uuid::from_u128(999));
        let shard_lower = ShardId(uuid::Uuid::from_u128(1));

        // Even though shard_higher has the higher ID, earlier HLC wins.
        let ordering = merge_ordering_tiebreak(&hlc_earlier, &hlc_later, shard_higher, shard_lower);
        assert_eq!(ordering, Ordering::Less);
    }
}
