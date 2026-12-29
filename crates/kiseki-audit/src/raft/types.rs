//! openraft type configuration for the Audit context.

use crate::raft_store::AuditCommand;
use kiseki_raft::KisekiNode;
use serde::{Deserialize, Serialize};
use std::io::Cursor;

/// Response from applying an audit command.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum AuditResponse {
    /// Event appended.
    Appended,
    /// Command completed.
    Ok,
    /// An `AppendEventFrom` whose `(origin_node, origin_incarnation,
    /// origin_seq)` was already applied: nothing appended. Last, so
    /// postcard indices stay put.
    Duplicate,
    /// To [`AuditCommand::Operations`].
    Operations(crate::operations::ledger::Answer),
    /// To [`AuditCommand::Age`]: whether it was carried out.
    Age(bool),
}

impl std::fmt::Display for AuditResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Appended => write!(f, "Appended"),
            Self::Ok => write!(f, "Ok"),
            Self::Duplicate => write!(f, "Duplicate"),
            Self::Age(done) => write!(f, "Age({done})"),
            Self::Operations(answer) => write!(f, "Operations({answer:?})"),
        }
    }
}

openraft::declare_raft_types!(
    /// Raft type config for Audit shards.
    pub AuditTypeConfig:
        D = AuditCommand,
        R = AuditResponse,
        NodeId = u64,
        Node = KisekiNode,
        SnapshotData = Cursor<Vec<u8>>,
);
