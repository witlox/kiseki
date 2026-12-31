//! Shard metadata and lifecycle types.
//!
//! A shard is the smallest unit of totally-ordered deltas, backed by
//! one Raft group. Automatic lifecycle: created when a namespace is
//! created, splits when thresholds are exceeded (I-L6).

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};

use crate::shard_kernel::shard_code_accepts_writes;

/// Shard lifecycle state (ADR-033/034).
///
/// State machine transitions (F-O6):
/// ```text
/// Healthy → Splitting (split trigger)
/// Healthy → Merging   (merge trigger)
/// Splitting → Healthy (split complete)
/// Merging → Healthy   (merge complete, for merged output shard)
/// Merging → Retiring  (merge complete, for input shards)
/// Retiring → removed  (after grace period)
/// ```
///
/// A shard in `Splitting` or `Merging` rejects the other operation
/// with `ShardBusy`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ShardState {
    /// All replicas healthy, leader elected.
    Healthy,
    /// Leader election in progress — writes rejected with retriable error.
    Election,
    /// Quorum lost — writes rejected, reads may continue if stale-ok.
    QuorumLost,
    /// Split in progress — writes accepted to the original shard,
    /// deltas for the new key range are buffered until the new shard
    /// is ready.
    Splitting,
    /// Merge in progress (ADR-034) — writes accepted during copy phase,
    /// rejected during cutover (< 50ms). Input shards transition to
    /// `Retiring` after cutover; output shard transitions to `Healthy`.
    Merging,
    /// Input shard after merge cutover (ADR-034) — reads continue for
    /// grace period (default 5 minutes), then Raft group is torn down.
    Retiring,
    /// Maintenance mode — writes rejected (retriable), reads and
    /// health queries continue (I-O6).
    Maintenance,
}

impl ShardState {
    /// Encode as a single byte for Raft `LogCommand` payloads.
    /// Stable byte values — adding a variant must use a fresh code,
    /// never re-use a retired one.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Healthy => 0,
            Self::Election => 1,
            Self::QuorumLost => 2,
            Self::Splitting => 3,
            Self::Merging => 4,
            Self::Retiring => 5,
            Self::Maintenance => 6,
        }
    }

    /// Admit a split of `shard_id` in this state (#374 item 4): only a
    /// `Healthy` shard may split, by the verified `split_admits` kernel.
    /// Maintenance refuses with the retriable `MaintenanceMode` (I-O6);
    /// any other state with `ShardBusy` (ADR-034 §5).
    ///
    /// # Errors
    /// `MaintenanceMode` or `ShardBusy` when the split is refused.
    pub fn admit_split(self, shard_id: ShardId) -> Result<(), crate::error::LogError> {
        if crate::shard_kernel::split_admits(self.as_u8()) {
            return Ok(());
        }
        Err(match self {
            Self::Maintenance => crate::error::LogError::MaintenanceMode(shard_id),
            Self::Splitting => crate::error::LogError::ShardBusy {
                shard_id,
                reason: "split in progress",
            },
            Self::Merging => crate::error::LogError::ShardBusy {
                shard_id,
                reason: "merge in progress",
            },
            _ => crate::error::LogError::ShardBusy {
                shard_id,
                reason: "shard not healthy",
            },
        })
    }

    /// Decode from the stable byte values produced by [`as_u8`].
    /// Returns `None` if the byte does not match a known variant —
    /// callers map this to a typed error rather than crashing on an
    /// unknown code (forward-compat with future variants).
    ///
    /// [`as_u8`]: Self::as_u8
    #[must_use]
    pub fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Healthy,
            1 => Self::Election,
            2 => Self::QuorumLost,
            3 => Self::Splitting,
            4 => Self::Merging,
            5 => Self::Retiring,
            6 => Self::Maintenance,
            _ => return None,
        })
    }

    /// Whether this shard accepts writes.
    #[must_use]
    pub const fn accepts_writes(self) -> bool {
        shard_code_accepts_writes(self.as_u8())
    }

    /// Admit a write to a shard in this state (I-O6), or the error that
    /// refuses it. The proven `shard_code_accepts_writes` kernel decides;
    /// the `match` only picks the error. Every store's append path calls
    /// this, so they cannot drift apart (before 2026-12-20 the production
    /// Raft store checked only the maintenance flag and admitted writes to a
    /// `Retiring` merge source).
    ///
    /// # Errors
    /// `MaintenanceMode` for `Maintenance` and `Retiring`,
    /// `LeaderUnavailable` for `Election`, `QuorumLost` for `QuorumLost`.
    pub fn admit_write(self, shard_id: ShardId) -> Result<(), crate::error::LogError> {
        if shard_code_accepts_writes(self.as_u8()) {
            return Ok(());
        }
        Err(match self {
            Self::Election => crate::error::LogError::LeaderUnavailable(shard_id),
            Self::QuorumLost => crate::error::LogError::QuorumLost(shard_id),
            _ => crate::error::LogError::MaintenanceMode(shard_id),
        })
    }

    /// Whether this shard is busy with a lifecycle operation (split or merge)
    /// and rejects the other operation (F-O6).
    #[must_use]
    pub const fn is_busy(self) -> bool {
        matches!(self, Self::Splitting | Self::Merging)
    }
}

/// Multi-dimension split thresholds (I-L6) and inline data config (ADR-030).
///
/// Any single dimension exceeding its ceiling forces a mandatory split.
/// The inline threshold determines whether small-file content is stored
/// in `small/objects` (metadata tier) or as a chunk extent on a
/// raw block device (data tier). See I-SF1, I-L9.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShardConfig {
    /// Maximum number of deltas before mandatory split.
    pub max_delta_count: u64,
    /// Maximum total byte size before mandatory split.
    pub max_byte_size: u64,
    /// Inline data threshold in bytes (ADR-030, I-SF1).
    ///
    /// Files with encrypted payload <= this size are stored inline
    /// in `small/objects`. Files above go to chunk block devices.
    /// Dynamic: computed from cluster topology, clamped to
    /// `[inline_floor, inline_ceiling]`. Changes are prospective only (I-L9).
    pub inline_threshold_bytes: u64,
    /// Hard lower bound for inline threshold (ADR-030).
    /// Metadata-like payloads (empty files, symlinks) always inline.
    pub inline_floor_bytes: u64,
    /// Hard upper bound for inline threshold (ADR-030).
    pub inline_ceiling_bytes: u64,
}

impl Default for ShardConfig {
    fn default() -> Self {
        Self {
            max_delta_count: 10_000_000,
            max_byte_size: 10 * 1024 * 1024 * 1024, // 10 GB
            inline_threshold_bytes: 4096,
            inline_floor_bytes: 128,
            inline_ceiling_bytes: 65536,
        }
    }
}

/// Shard metadata — returned by `shard_health`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShardInfo {
    /// Shard identifier.
    pub shard_id: ShardId,
    /// Owning tenant.
    pub tenant_id: OrgId,
    /// Current Raft members.
    pub raft_members: Vec<NodeId>,
    /// The Raft voters among `raft_members`; the rest are learners (D28g).
    pub voters: Vec<NodeId>,
    /// Current leader (if elected).
    pub leader: Option<NodeId>,
    /// Highest committed sequence number.
    pub tip: SequenceNumber,
    /// Total number of committed deltas.
    pub delta_count: u64,
    /// Total byte size of committed deltas.
    pub byte_size: u64,
    /// Current lifecycle state.
    pub state: ShardState,
    /// Split thresholds.
    pub config: ShardConfig,
    /// Key range: `[range_start, range_end)`. Full range = `[0x00..00, 0xFF..FF]`.
    /// Key range lower bound (inclusive).
    pub range_start: [u8; 32],
    /// Key range upper bound (exclusive).
    pub range_end: [u8; 32],
    /// The splits it comes from, the first one first (ADR-033 §3a).
    pub born: Vec<crate::splitting::Born>,
    /// The shards it gave a part of its keys to, as of `tip`.
    pub children: Vec<ShardId>,
}

/// What a replica of a shard says about small objects (`I-SF1`, `I-SF7`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InlineNow {
    /// The bytes of them that it has applied since it was opened.
    pub bytes: u64,
    /// The largest size that goes into the log, as the log says it.
    pub threshold: u64,
}

/// What a replica of a shard has taken in (`I-L6`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TakenIn {
    /// The bytes that it has applied since it was opened: of the deltas, each as in
    /// [`ShardInfo::byte_size`], and of the small objects that came with them.
    pub bytes: u64,
    /// The time up to which the log has decided what is in it, by the log's own word: in
    /// milliseconds since 1970, or 0 before it says any. A replica that catches up goes
    /// through it faster than the clock does. It stands still while nobody writes.
    pub log_ms: u64,
    /// How many deltas `bytes` is of. Each has one small object at most.
    pub deltas: u64,
}

#[cfg(test)]
mod tests {
    use super::ShardState;
    use crate::error::LogError;
    use kiseki_common::ids::ShardId;

    /// The error contract of `admit_write` for every state (adversary review
    /// of #470: the `Election` and `QuorumLost` arms had no test).
    #[test]
    fn admit_write_refuses_with_the_state_s_error() {
        let id = ShardId(uuid::Uuid::from_u128(7));
        for s in [
            ShardState::Healthy,
            ShardState::Splitting,
            ShardState::Merging,
        ] {
            assert!(s.admit_write(id).is_ok(), "{s:?}");
        }
        for s in [ShardState::Maintenance, ShardState::Retiring] {
            assert!(
                matches!(s.admit_write(id), Err(LogError::MaintenanceMode(_))),
                "{s:?}"
            );
        }
        assert!(matches!(
            ShardState::Election.admit_write(id),
            Err(LogError::LeaderUnavailable(_))
        ));
        assert!(matches!(
            ShardState::QuorumLost.admit_write(id),
            Err(LogError::QuorumLost(_))
        ));
    }
}
