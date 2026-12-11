//! Zero-dependency pure invariant kernel mirroring core Kiseki scalar/enum
//! domain invariants from `kiseki-common`, `kiseki-log`, and `kiseki-control`
//! whose production files import external crates (`serde`, `thiserror`, `std::collections::HashMap`).
//!
//! Verified whole-crate (`scope = crate`, Profile v1, `lean-miri`-bridged):
//! - `I-T5`: Hybrid Logical Clock (`crates/kiseki-common/src/time.rs:62-79`)
//! - `I-L4` & `I-A4`: Multi-consumer + audit GC watermark boundary (`crates/kiseki-log/src/watermark.rs:47-55`)
//! - `I-O6` / `F-O6`: Shard lifecycle write-admission gating (`crates/kiseki-log/src/shard.rs:24-88`)
//! - `I-N4`: Node drain `REPLICATION_FACTOR` capacity pre-check (`crates/kiseki-control/src/node_lifecycle.rs:248-279`)

/// Shard lifecycle states mirroring `kiseki_log::shard::ShardState`
/// (`crates/kiseki-log/src/shard.rs:24-45`, ADR-033 / ADR-034 / F-O6 / I-O6).
pub enum ShardLifecycleState {
    Healthy,
    Election,
    QuorumLost,
    Splitting,
    Merging,
    Retiring,
    Maintenance,
}

/// Returns `true` iff `HybridLogicalClock::tick` produces `Ok(_)` rather than
/// `Err(HlcExhausted)` (`crates/kiseki-common/src/time.rs:62-79`, `I-T5`).
pub fn hlc_tick_valid(phys_ms: u64, logical: u32, now_ms: u64) -> bool {
    if now_ms > phys_ms {
        true
    } else if logical < u32::MAX {
        true
    } else {
        phys_ms < u64::MAX
    }
}

/// Physical millisecond component produced by `HybridLogicalClock::tick`
/// (`crates/kiseki-common/src/time.rs:62-79`, `I-T5`).
pub fn hlc_tick_phys(phys_ms: u64, logical: u32, now_ms: u64) -> u64 {
    if now_ms > phys_ms {
        now_ms
    } else if logical < u32::MAX {
        phys_ms
    } else if phys_ms < u64::MAX {
        phys_ms + 1
    } else {
        phys_ms
    }
}

/// Logical counter component produced by `HybridLogicalClock::tick`
/// (`crates/kiseki-common/src/time.rs:62-79`, `I-T5`).
pub fn hlc_tick_logical(phys_ms: u64, logical: u32, now_ms: u64) -> u32 {
    if now_ms > phys_ms {
        0
    } else if logical < u32::MAX {
        logical + 1
    } else if phys_ms < u64::MAX {
        0
    } else {
        logical
    }
}

/// Multi-consumer + audit log delta GC eligibility mirroring
/// `ConsumerWatermarks::gc_boundary` (`crates/kiseki-log/src/watermark.rs:47-55`,
/// `I-L4` & `I-A4`).
pub fn is_delta_gc_eligible(
    delta_seq: u64,
    wm_nfs: u64,
    wm_s3: u64,
    wm_audit: u64,
) -> bool {
    let min_views = if wm_nfs <= wm_s3 { wm_nfs } else { wm_s3 };
    let gc_boundary = if min_views <= wm_audit { min_views } else { wm_audit };
    delta_seq < gc_boundary
}

/// Shard write-admission predicate mirroring `ShardState::accepts_writes`
/// (`crates/kiseki-log/src/shard.rs:86-88`, `I-O6` / `F-O6`).
pub fn shard_accepts_writes(state: ShardLifecycleState) -> bool {
    match state {
        ShardLifecycleState::Healthy
        | ShardLifecycleState::Splitting
        | ShardLifecycleState::Merging => true,
        ShardLifecycleState::Election
        | ShardLifecycleState::QuorumLost
        | ShardLifecycleState::Retiring
        | ShardLifecycleState::Maintenance => false,
    }
}

/// Node drain capacity pre-check mirroring `NodeLifecycle::precheck`
/// (`crates/kiseki-control/src/node_lifecycle.rs:248-279`, `I-N4`).
pub fn can_drain_node(
    candidate_eligible_excluding_target: u32,
    target_voter_shards: u32,
    replication_factor: u32,
) -> bool {
    if target_voter_shards > 0 && candidate_eligible_excluding_target < replication_factor {
        return false;
    }
    true
}
