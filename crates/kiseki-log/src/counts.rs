//! Which log counts the references of a shard that was merged into another one
//! (ADR-034 §2b).
//!
//! While the merge is still in progress in the log of the lower shard, that log is
//! *sealed*: it gives up no reference and moves no fragment. The log of the upper shard
//! *takes* its living rows, part by part. With the *end* the lower one drops them, and
//! says from then on who counts.

use kiseki_common::ids::{ChunkId, OrgId, ShardId};
use serde::{Deserialize, Serialize};

use crate::raft::state_machine::ClusterChunkStateEntry;

/// Whose row it is and of which chunk, in the order in which rows are taken.
pub type RowKey = ([u8; 16], [u8; 32]);

/// The key of a row as the log has it.
pub(crate) fn chunk_of((tenant, chunk): RowKey) -> (OrgId, ChunkId) {
    (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(chunk))
}

/// The reverse of [`chunk_of`].
pub(crate) fn key_of((tenant, chunk): &(OrgId, ChunkId)) -> RowKey {
    (*tenant.0.as_bytes(), chunk.0)
}

/// Living rows of a sealed shard, for the one that it was merged into.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CountsPart {
    /// The sealed shard.
    pub from: ShardId,
    /// The row that they come after. `None`: they are the first ones.
    pub after: Option<RowKey>,
    /// The rows, in the order of their keys.
    pub rows: Vec<(RowKey, ClusterChunkStateEntry)>,
    /// There are no more.
    pub last: bool,
}

/// What is left of a merged shard whose log is gone (ADR-034 §2b). It never changes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClosedShard {
    /// Whose it was.
    pub tenant: OrgId,
    /// The shards that it gave its keys to, one part after the other. The last one is the one
    /// that it was merged into, and counts for it.
    pub gave_to: Vec<ShardId>,
}

impl ClosedShard {
    /// Who counts for it, or knows who does.
    #[must_use]
    pub fn counts_in(&self) -> Option<ShardId> {
        self.gave_to.last().copied()
    }
}

/// How far a shard is with the rows of the one that was merged into it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Taking {
    /// That shard.
    pub from: ShardId,
    /// The last row that it took.
    pub after: Option<RowKey>,
}

/// What a shard's log says of who counts.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    sealed: bool,
    gone_to: Option<ShardId>,
    taking: Option<Taking>,
}

impl Counts {
    /// The shard has its rows no longer, or will not have them soon, and so gives up no
    /// reference.
    #[must_use]
    pub fn sealed(&self) -> bool {
        self.sealed
    }

    /// The shard that counts for this one now.
    #[must_use]
    pub fn gone_to(&self) -> Option<ShardId> {
        self.gone_to
    }

    /// Whose rows this shard is taking.
    #[must_use]
    pub fn taking(&self) -> Option<&Taking> {
        self.taking.as_ref()
    }

    /// The rows have to stay as they are: another shard is reading them.
    #[must_use]
    pub fn are_being_taken(&self) -> bool {
        self.sealed && self.gone_to.is_none()
    }

    pub(crate) fn seal(&mut self) {
        self.sealed = true;
    }

    pub(crate) fn gone(&mut self, to: ShardId) {
        self.gone_to = Some(to);
    }

    pub(crate) fn begin_to_take(&mut self, from: ShardId) {
        self.taking = Some(Taking { from, after: None });
    }

    /// Whether `part` is the next one.
    pub(crate) fn is_next(&self, part: &CountsPart) -> bool {
        let at = Taking {
            from: part.from,
            after: part.after,
        };
        self.taking == Some(at) && (part.last || !part.rows.is_empty())
    }

    /// `part` is taken.
    pub(crate) fn took(&mut self, part: &CountsPart) {
        self.taking = (!part.last).then(|| Taking {
            from: part.from,
            after: part.rows.last().map(|(key, _)| *key),
        });
    }
}

/// `shards`, and instead of each whose log is gone those that it gave its keys to.
pub fn still_open(log: &dyn crate::traits::LogOps, mut shards: Vec<ShardId>) -> Vec<ShardId> {
    let mut open = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while let Some(shard) = shards.pop() {
        if !seen.insert(shard) {
            continue;
        }
        match log.closed(shard) {
            Some(closed) => shards.extend(closed.gave_to),
            None => open.push(shard),
        }
    }
    open
}

/// Who counts the references that `shard` counted once, as far as this node knows.
///
/// # Errors
/// This node does not have one of the shards.
pub async fn who_counts(
    log: &dyn crate::traits::LogOps,
    mut shard: ShardId,
) -> Result<ShardId, crate::error::LogError> {
    // Counts only go to a shard of higher keys.
    while let Some(next) = log.counts_went_to(shard).await? {
        shard = next;
    }
    Ok(shard)
}
