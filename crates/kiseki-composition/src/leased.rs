//! Whether a shard has the files that somebody asks a lease for (ADR-042 §9.1 L1). Its log
//! does not know them, so its leader looks here.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::ids::{CompositionId, NamespaceId, SequenceNumber, ShardId};
use kiseki_log::error::LogError;
use kiseki_log::leases::LeasedFile;

use crate::composition::CompositionStore;

/// How long a look waits for this node to have the log.
const LOOK_WITHIN: Duration = Duration::from_secs(5);

/// Whether all `files` are the shard's, once this node has its log up to `at`.
///
/// # Errors
/// `Unavailable`: this node does not have the log that far, or cannot read its file table.
pub async fn files_here(
    store: Arc<CompositionStore>,
    shard: ShardId,
    at: SequenceNumber,
    files: Vec<LeasedFile>,
) -> Result<bool, LogError> {
    let applied = || store.applied(shard).is_ok_and(|applied| applied >= at);
    let until = Instant::now() + LOOK_WITHIN;
    if !store.hydration().wait_until(until, applied).await {
        return Err(LogError::Unavailable);
    }
    for file in files {
        // One look: a file does not leave between the two answers.
        let owner = store.with_storage_locked(|s| {
            let now = s.file_lookup(CompositionId(file.file))?;
            let now = now.filter(|now| now.ns == NamespaceId(file.namespace));
            now.map_or(Ok(None), |now| s.owner_of(now.object.id))
        });
        let owner = owner.map_err(|e| {
            tracing::warn!(shard = %shard.0, error = %e, "lease: the file table does not answer");
            LogError::Unavailable
        })?;
        if owner != Some(shard) {
            return Ok(false);
        }
    }
    Ok(true)
}
