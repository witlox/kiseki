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
}

impl std::fmt::Display for KeyResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Epoch(e) => write!(f, "Epoch({e})"),
            Self::Ok => write!(f, "Ok"),
            Self::Shredded => write!(f, "Shredded"),
            Self::RotationRefused { current } => write!(f, "RotationRefused(current={current})"),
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
