//! openraft type configuration for the key manager.

use std::io::Cursor;

use kiseki_raft::KisekiNode;
use serde::{Deserialize, Serialize};

use crate::raft_store::KeyCommand;

/// Response from applying a key command through Raft.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum KeyResponse {
    /// Epoch created or rotated to.
    Epoch(u64),
    /// Command completed successfully.
    Ok,
    /// Tenant key group: the tenant was crypto-shredded, so the command
    /// was refused.
    Shredded,
    /// A KEK rotation not admitted: the tenant is unknown, or the epoch is
    /// not the one after `current` (#373 item 4).
    RotationRefused {
        /// The tenant's current epoch (0 when unknown).
        current: u64,
    },
    /// D26a: a break-glass shred request was recorded under this id.
    ShredProposed(u64),
    /// D26a: a break-glass step was refused, and why.
    ShredRefused(String),
    /// D26a: the break-glass shred ran; `acknowledged` is false for a
    /// force override.
    ShredExecuted {
        /// The tenant admin acknowledged it.
        acknowledged: bool,
    },
    /// Epochs are not retired, or a retirement is not cancelled, and why.
    RetirementRefused(String),
    /// ADR-028: a step towards a key of the tenant's own was refused, and why.
    OwnKeyRefused(String),
    /// ADR-028: the tenant is to take a key of its own, and has none in force: no
    /// keys were made.
    OwnKeyAwaited,
    /// ADR-003: the keys of all epochs up to this one are destroyed.
    EpochsDestroyed(u64),
}

impl std::fmt::Display for KeyResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Epoch(e) => write!(f, "Epoch({e})"),
            Self::Ok => write!(f, "Ok"),
            Self::Shredded => write!(f, "Shredded"),
            Self::RotationRefused { current } => write!(f, "RotationRefused(current={current})"),
            Self::ShredProposed(id) => write!(f, "ShredProposed({id})"),
            Self::ShredRefused(why) => write!(f, "ShredRefused({why})"),
            Self::ShredExecuted { acknowledged } => {
                write!(f, "ShredExecuted(acknowledged={acknowledged})")
            }
            Self::RetirementRefused(why) => write!(f, "RetirementRefused({why})"),
            Self::OwnKeyRefused(why) => write!(f, "OwnKeyRefused({why})"),
            Self::OwnKeyAwaited => write!(f, "OwnKeyAwaited"),
            Self::EpochsDestroyed(up_to) => write!(f, "EpochsDestroyed(up to {up_to})"),
        }
    }
}

openraft::declare_raft_types!(
    /// Raft type configuration for the key manager.
    pub KeyTypeConfig:
        D = KeyCommand,
        R = KeyResponse,
        NodeId = u64,
        Node = KisekiNode,
        SnapshotData = Cursor<Vec<u8>>,
);
