//! openraft type configuration for the Log context.

use std::io::Cursor;

use kiseki_raft::KisekiNode;
use serde::{Deserialize, Serialize};

use crate::raft_store::LogCommand;

/// Response from applying a log command through Raft.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum LogResponse {
    /// Delta appended with this sequence number.
    Appended(u64),
    /// Command completed.
    Ok,
    /// Phase 16c: a `DecrementChunkRefcount` apply observed a refcount
    /// transition. `true` = the entry just tombstoned (refcount hit 0)
    /// and the leader should fan `DeleteFragment` out to the placement
    /// list. `false` = decremented but refcount > 0.
    DecrementOutcome(bool),
    /// I-O6 at apply time: a write command reached the log after the shard
    /// stopped admitting writes, and was refused before mutating anything.
    /// Carries the effective state's code (`ShardState::as_u8`).
    Refused(u8),
    /// `I-L16`: the intents of a batch were not in the order of their
    /// sequences. Nothing was changed.
    Disordered,
    /// `I-L15` at apply time (ADR-033 §3a): the key of an append was no
    /// longer in the shard's range when its entry came. Nothing was changed.
    OutOfRange,
    /// The state of the shard's splits does not allow the command (ADR-033
    /// §3a). Nothing was changed.
    SplitForbids,
    /// `I-L16`: the floor has passed the sequence of an append that enters the
    /// log once. It is in the log up to this position, or in none and never will
    /// be. Nothing was changed.
    RuledOut(u64),
    /// The read pins that were asked for, in their order. `None`: there is no room.
    Pinned(Vec<Option<crate::pins::PinEntry>>),
    /// What became of a change to a lease.
    Lease(crate::leases::LeaseAnswer),
    /// `I-NG12`: a change came under a lease that is not that of its file. Nothing was changed.
    Fenced {
        /// The token of the file's lease, 0 if it has none.
        current: u64,
        /// Whether the log took the same change earlier.
        taken_before: crate::leases::TakenBefore,
    },
    /// ADR-034 §2b: another shard counts for this one, or is about to. Nothing was changed.
    CountsElsewhere,
}

impl LogResponse {
    /// The error a write command's caller gets for this response: `Ok` for
    /// `Appended`, the state's admission error for `Refused`, else
    /// `Unavailable`.
    ///
    /// # Errors
    /// As described.
    pub fn appended(
        &self,
        shard_id: kiseki_common::ids::ShardId,
    ) -> Result<u64, crate::error::LogError> {
        match self {
            Self::Appended(seq) => Ok(*seq),
            Self::Refused(code) => Err(crate::shard::ShardState::from_u8(*code)
                .unwrap_or(crate::shard::ShardState::Maintenance)
                .admit_write(shard_id)
                .err()
                .unwrap_or(crate::error::LogError::MaintenanceMode(shard_id))),
            Self::OutOfRange => Err(crate::error::LogError::KeyOutOfRange(shard_id)),
            Self::Fenced {
                current,
                taken_before,
            } => Err(crate::error::LogError::LeaseFenced {
                current: *current,
                taken_before: *taken_before,
            }),
            Self::Ok
            | Self::DecrementOutcome(_)
            | Self::Disordered
            | Self::SplitForbids
            | Self::Pinned(_)
            | Self::Lease(_)
            | Self::CountsElsewhere
            | Self::RuledOut(_) => Err(crate::error::LogError::Unavailable),
        }
    }
}

impl std::fmt::Display for LogResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Appended(seq) => write!(f, "Appended({seq})"),
            Self::Ok => write!(f, "Ok"),
            Self::DecrementOutcome(tomb) => write!(f, "DecrementOutcome({tomb})"),
            Self::Refused(code) => write!(f, "Refused({code})"),
            Self::Disordered => write!(f, "Disordered"),
            Self::OutOfRange => write!(f, "OutOfRange"),
            Self::SplitForbids => write!(f, "SplitForbids"),
            Self::RuledOut(tip) => write!(f, "RuledOut({tip})"),
            Self::Pinned(made) => write!(f, "Pinned({})", made.iter().flatten().count()),
            Self::Lease(answer) => write!(f, "Lease({answer:?})"),
            Self::Fenced { current, .. } => write!(f, "Fenced(current={current})"),
            Self::CountsElsewhere => write!(f, "CountsElsewhere"),
        }
    }
}

openraft::declare_raft_types!(
    /// Raft type configuration for Log shards.
    pub LogTypeConfig:
        D = LogCommand,
        R = LogResponse,
        NodeId = u64,
        Node = KisekiNode,
        SnapshotData = Cursor<Vec<u8>>,
);
