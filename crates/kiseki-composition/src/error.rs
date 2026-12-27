//! Composition errors.

use kiseki_common::error::{KisekiError, PermanentError};
use kiseki_common::ids::{CompositionId, NamespaceId, ShardId};

use crate::sealing::DeltaCodecError;

/// Errors from composition operations.
#[derive(Debug, thiserror::Error)]
pub enum CompositionError {
    /// Namespace not found.
    #[error("namespace not found: {0:?}")]
    NamespaceNotFound(NamespaceId),

    /// Composition not found.
    #[error("composition not found: {0:?}")]
    CompositionNotFound(CompositionId),

    /// Cross-shard rename — return `EXDEV` (I-L8).
    #[error("cross-shard rename: source {0:?}, target {1:?}")]
    CrossShardRename(ShardId, ShardId),

    /// Namespace is read-only.
    #[error("namespace is read-only: {0:?}")]
    ReadOnlyNamespace(NamespaceId),

    /// This node holds as many writes that are not in the log yet as it
    /// may (`KISEKI_COMPOSITION_PENDING_MAX`). Retriable.
    #[error("too many writes are waiting to enter the log")]
    PendingFull,

    /// A directory has the name, and an object does not take it.
    #[error("a directory has this name")]
    NameIsDirectory,

    /// The file is not the version any more that the new one was made from.
    #[error("the file was changed meanwhile")]
    FileChanged,

    /// Longer than [`crate::look::LONGEST_NAME`].
    #[error("the name is too long")]
    NameTooLong,

    /// Something has the name already.
    #[error("the name is taken")]
    NameTaken,

    /// Multipart upload not found.
    #[error("multipart upload not found: {0}")]
    MultipartNotFound(String),

    /// Multipart not finalized — parts still pending.
    #[error("multipart not finalized: {0}")]
    MultipartNotFinalized(String),

    /// Another request, or the hydrator, came in between: what the caller
    /// knew of the upload no longer holds.
    #[error("multipart upload changed meanwhile: {0}")]
    MultipartChanged(String),

    /// The upload has no part with this number and the content that the
    /// client names.
    #[error("the upload has no part {0} with this ETag")]
    PartNotFound(u32),

    /// Version not found.
    #[error("version not found: {0:?} v{1}")]
    VersionNotFound(CompositionId, u64),

    /// Underlying persistent-storage failure (ADR-040). The string
    /// carries the typed kind from `PersistentStoreError` for
    /// metric/log fan-out; opaque to callers above the gateway.
    #[error("composition storage: {0}")]
    Storage(String),

    /// S3-style conditional check (`If-None-Match` / `If-Match`)
    /// rejected the write. Surfaces from
    /// [`crate::composition::CompositionStore::create_with_name_conditional`]
    /// — the gateway maps this to HTTP 412 Precondition Failed.
    #[error("composition precondition failed: {0}")]
    PreconditionFailed(String),

    /// A stored name or attribute could not be sealed or opened (I-L7).
    #[error("object name: {0}")]
    Name(#[from] DeltaCodecError),

    /// The tenant's key is not the one this namespace's names were sealed
    /// under. Refused: every lookup would otherwise answer "no such object".
    #[error("tenant key does not match the names stored in namespace {0:?}")]
    NameKeyMismatch(NamespaceId),

    /// Caller passed an inconsistent argument (e.g. `chunk_plaintext_lens`
    /// length doesn't match `chunks` length on `create_with_lens`).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

impl From<CompositionError> for KisekiError {
    fn from(e: CompositionError) -> Self {
        KisekiError::Permanent(PermanentError::InvariantViolation(e.to_string()))
    }
}

// Surface persistent-storage failures up through the composition API
// as opaque-string `Storage(_)` errors. Callers above the gateway see
// them via `GatewayError::Upstream(string)`; the discriminator lives
// in `kiseki_composition_decode_errors_total{kind=...}` (ADR-040 §D10).
impl From<crate::persistent::PersistentStoreError> for CompositionError {
    fn from(e: crate::persistent::PersistentStoreError) -> Self {
        // SchemaTooNew is a "binary too old" boot-time error; surface
        // its kind label so the metric can route correctly.
        let kind = e.metric_kind();
        Self::Storage(format!("{kind}: {e}"))
    }
}
